use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::path::Path;

pub const EFFORT: &str = "low";

const WINDOW_DAYS: i64 = 30;
const SHARE_TOOL: &str = "ShareOnboardingGuide";
const MAX_TRANSCRIPT: u64 = 52_428_800;
const FIRST_MESSAGE_UNITS: usize = 200;
const MAX_DESCRIPTORS: usize = 60;
const PROVENANCE: &str = "<artifact-content-authored-by-others/>";
const MAX_TOOL_NAME: usize = 128;

const COMMAND_LINE: &str = "\"content\":\"<command-name>/";
const MESSAGE_LINE: &str = "\"content\":\"<command-message>";
const TOOL_USE: &str = "\"type\":\"tool_use\"";
const CUSTOM_TITLE: &str = "\"type\":\"custom-title\"";
const PR_LINK: &str = "\"type\":\"pr-link\"";
const USER_ROLE: &str = "\"role\":\"user\"";
const SESSION_OWNER: &str = "\"type\":\"session-owner\"";
const HISTORY_SUPPRESSION: &str = "\"type\":\"history-suppression\"";
const CREDENTIAL_ORG: &str = "\"type\":\"credential_org\"";
const HYBRID_ORGANIZATION: &str = "\"type\":\"hybrid-organization\"";

pub fn enabled() -> bool {
    crate::config::growthbook_feature("tengu_logical_nebula").is_none_or(|value| value == Value::Bool(true))
}

pub fn allowed_tools() -> Vec<String> {
    let mut tools = vec!["Bash(ls *)".to_string(), SHARE_TOOL.to_string()];
    if !crate::flags::on("tengu_stateful_nautilus") {
        tools.insert(0, "Edit(ONBOARDING.md)".to_string());
    }
    tools
}

pub fn prompt(cwd: &Path) -> String {
    let served = crate::config::growthbook_feature("tengu_flint_harbor_prompt");
    let text = |key: &str| served.as_ref().and_then(|value| value.get(key)).and_then(Value::as_str).map(str::to_string);
    let template = text("prompt").unwrap_or_else(|| PROMPT.to_string());
    let guide = text("guideTemplate").unwrap_or_else(|| GUIDE_TEMPLATE.to_string());
    let days = served
        .as_ref()
        .and_then(|value| value.get("windowDays"))
        .and_then(Value::as_f64)
        .map_or(WINDOW_DAYS, |days| days.floor().clamp(1.0, 365.0) as i64);
    crate::config::set_global_setting("teamOnboardingLastUsedAt", json!(chrono::Utc::now().timestamp_millis()));
    compose(&template, &guide, days, &usage_data(cwd, days), share_enabled())
}

fn compose(template: &str, guide: &str, days: i64, usage: &str, share: bool) -> String {
    let mut body = template
        .replace("{{WINDOW_DAYS}}", &days.to_string())
        .replace("{{GUIDE_TEMPLATE}}", guide)
        .replace("{{USAGE_DATA}}", usage);
    body.push_str(REFUSED_WRITE);
    if share {
        body.push_str(SHARE);
    }
    body
}

fn share_enabled() -> bool {
    let served = crate::config::growthbook_feature("tengu_flint_harbor_share")
        .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)) && value != json!(0) && value != json!(""));
    enabled()
        && !crate::config::essential_traffic_only()
        && crate::policy_limits::allowed("allow_team_onboarding")
        && crate::oauth::load().is_some()
        && (!crate::flags::on("tengu_crispy_pine") || login_alone())
        && served
}

fn login_alone() -> bool {
    crate::org_state::claude_ai_auth()
        && crate::runtime_env::var("ANTHROPIC_CUSTOM_HEADERS").map_or(true, |headers| headers.trim().is_empty())
        && crate::tips::first_party_base_url()
}

fn usage_data(cwd: &Path, days: i64) -> String {
    let owner = owner();
    let org = crate::org_state::current_credential_org();
    let now = chrono::Utc::now().timestamp_millis();
    let parse_rows = crate::flags::on("tengu_polished_beacon");
    let scan = scan(&crate::config::project_dir(cwd), days, owner.as_ref(), org.as_deref(), now, parse_rows);
    let servers = mcp_json_servers(cwd);
    let generated_by = git(cwd, &["config", "user.name"]);
    let remote = git(cwd, &["remote", "get-url", "origin"]);
    let repo = crate::git_remote::normalized_remote(&remote)
        .unwrap_or_else(|| cwd.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default());
    let mut out = Map::new();
    out.insert("sessionProvenance".into(), json!(PROVENANCE));
    if !generated_by.is_empty() {
        out.insert("generatedBy".into(), json!(generated_by));
    }
    out.insert("currentRepo".into(), json!(repo));
    out.insert("windowDays".into(), json!(days));
    out.insert("sessionCount".into(), json!(scan.files));
    out.insert("sessionsLeftOut".into(), json!(scan.left_out));
    out.insert("slashCommands".into(), Value::Array(by_count(&scan.slash).into_iter().map(|(name, count)| json!({"name": format!("/{name}"), "count": count})).collect()));
    out.insert("mcpServers".into(), Value::Array(by_count(&scan.mcp).into_iter().map(|(name, count)| {
        let mut server = Map::new();
        server.insert("name".into(), json!(name));
        server.insert("callCount".into(), json!(count));
        if let Some(origin) = servers.get(name).and_then(|server| server.get("url")).and_then(Value::as_str).and_then(url_origin) {
            server.insert("urlOrigin".into(), json!(origin));
        }
        Value::Object(server)
    }).collect()));
    out.insert("sessionDescriptors".into(), Value::Array(scan.descriptors.iter().map(Descriptor::to_json).collect()));
    let text = serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_default();
    if parse_rows { mask_mentions(&text) } else { text }
}

fn by_count(counts: &IndexMap<String, i64>) -> Vec<(&String, &i64)> {
    let mut entries: Vec<(&String, &i64)> = counts.iter().collect();
    entries.sort_by(|a, b| b.1.cmp(a.1));
    entries
}

fn url_origin(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if parsed.scheme() == "blob" {
        return None;
    }
    let origin = parsed.origin().ascii_serialization();
    (origin != "null").then_some(origin)
}

fn git(cwd: &Path, args: &[&str]) -> String {
    crate::sandbox::helper_env::launch(crate::platform::command("git")
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()))
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default()
}

fn mcp_json_servers(cwd: &Path) -> Map<String, Value> {
    let text = match std::fs::read_to_string(cwd.join(".mcp.json")) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                crate::skills::debug_log_at("ERROR", &format!("team-onboarding: failed to read .mcp.json: {error}"));
            }
            return Map::new();
        }
    };
    match serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(&text)) {
        Ok(Value::Object(mut doc)) => match doc.remove("mcpServers") {
            Some(Value::Object(servers)) => servers,
            _ => Map::new(),
        },
        Ok(_) => Map::new(),
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("team-onboarding: failed to read .mcp.json: {error}"));
            Map::new()
        }
    }
}

fn mask_mentions(text: &str) -> String {
    let opens = |c: char| crate::session_title::js_space(c) || matches!(c, '\u{3002}' | '\u{3001}' | '\u{ff1f}' | '\u{ff01}');
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let masked = c == '@' && prev.is_none_or(opens) && !chars.peek().is_some_and(|next| crate::session_title::js_space(*next));
        out.push(if masked { '\u{ff20}' } else { c });
        prev = Some(c);
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Owner {
    account: String,
    organization: Option<String>,
}

impl Owner {
    fn stands_in(&self) -> bool {
        matches!(self.account.as_str(), "ANTHROPIC_PROFILE" | "CLAUDE_CODE_OAUTH_TOKEN" | "ANTHROPIC_FEDERATION_RULE_ID")
    }

    fn api_credential(&self) -> bool {
        matches!(self.account.as_str(), "ANTHROPIC_API_KEY" | "ANTHROPIC_AUTH_TOKEN" | "apiKeyHelper")
    }
}

fn owner() -> Option<Owner> {
    let set = |key: &str| crate::runtime_env::var(key).is_ok_and(|value| !value.is_empty());
    if !crate::org_state::claude_ai_auth() {
        if crate::tips::provider() != "firstParty" || set("CLAUDE_CODE_HOST_AUTH_ENV_VAR") || set("ANTHROPIC_UNIX_SOCKET") {
            return None;
        }
        let helper = || crate::config::settings_sources().iter().any(|(_, source)| source.get("apiKeyHelper").and_then(Value::as_str).is_some_and(|helper| !helper.is_empty()));
        let account = if set("ANTHROPIC_AUTH_TOKEN") {
            "ANTHROPIC_AUTH_TOKEN"
        } else if set("ANTHROPIC_API_KEY") {
            "ANTHROPIC_API_KEY"
        } else if helper() {
            "apiKeyHelper"
        } else {
            return None;
        };
        return Some(Owner { account: account.to_string(), organization: None });
    }
    if set("CLAUDE_CODE_OAUTH_TOKEN") {
        return Some(Owner {
            account: "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
            organization: crate::runtime_env::var("CLAUDE_CODE_ORGANIZATION_UUID").ok().map(|org| org.to_lowercase()),
        });
    }
    let account = crate::config::global_oauth_account()?;
    Some(Owner {
        account: account.get("accountUuid")?.as_str()?.to_string(),
        organization: account.get("organizationUuid").and_then(Value::as_str).map(str::to_string),
    })
}

fn same_owner(account: Option<&str>, organization: Option<&str>, owner: Option<&Owner>) -> bool {
    let Some(owner) = owner else { return false };
    account.is_some_and(|account| !account.is_empty() && account == owner.account)
        && organization.filter(|org| !org.is_empty()) == owner.organization.as_deref().filter(|org| !org.is_empty())
}

fn capture<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let start = line.find(key)? + key.len();
    let rest = &line[start..];
    Some(&rest[..rest.find('"')?])
}

fn object(line: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ownership {
    Other,
    Account,
    Organization,
    Unknown,
}

fn ownership(lines: &[&str], owner: Option<&Owner>, org: Option<&str>) -> Ownership {
    let foreign = lines.iter().any(|line| {
        line.contains(HISTORY_SUPPRESSION)
            || (line.contains(CREDENTIAL_ORG) && org.is_none_or(|org| capture(line, "\"organizationUuid\":\"").map(str::to_lowercase).as_deref() != Some(org)))
            || (line.contains(SESSION_OWNER) && !same_owner(capture(line, "\"accountUuid\":\""), capture(line, "\"organizationUuid\":\""), owner))
    });
    let found = if foreign {
        Ownership::Other
    } else if !owner.is_some_and(Owner::stands_in)
        && lines.iter().any(|line| line.contains(SESSION_OWNER) && object(line).is_some_and(|row| row.get("type") == Some(&json!("session-owner"))))
    {
        Ownership::Account
    } else if lines.iter().any(|line| {
        line.contains(CREDENTIAL_ORG)
            && object(line).is_some_and(|row| row.get("type") == Some(&json!("attachment")) && row.get("attachment").and_then(|a| a.get("type")) == Some(&json!("credential_org")))
    }) {
        Ownership::Organization
    } else {
        Ownership::Unknown
    };
    if found != Ownership::Other && start_unproven(lines) { Ownership::Unknown } else { found }
}

fn start_unproven(lines: &[&str]) -> bool {
    let mut replies: Vec<Option<String>> = Vec::new();
    for line in lines {
        if line.trim_matches(crate::session_title::js_space).is_empty() {
            continue;
        }
        let Some(row) = object(line) else { return true };
        if row.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            if row.get("compactMetadata").and_then(|meta| meta.get("preCompactOrganizationsCoverStart")) == Some(&Value::Bool(true)) {
                return false;
            }
            let pieces: std::collections::HashSet<&str> = line.split('"').collect();
            return replies.iter().all(|uuid| uuid.as_deref().is_some_and(|uuid| pieces.contains(uuid)));
        }
        if row.get("type").and_then(Value::as_str) == Some("assistant")
            && row.get("message").and_then(|message| message.get("model")).and_then(Value::as_str) != Some("<synthetic>")
        {
            replies.push(row.get("uuid").and_then(Value::as_str).map(str::to_string));
        }
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Provider {
    Unknown,
    None,
    Mixed,
    Organization(String),
    Retention { owner: Map<String, Value>, otherwise_unknown: bool },
}

fn provider(text: &str) -> Provider {
    let mut named: Option<String> = None;
    let mut mixed = false;
    for line in text.split('\n').filter(|line| line.contains(HYBRID_ORGANIZATION)) {
        let Some(org) = object(line)
            .filter(|row| row.get("type") == Some(&json!("hybrid-organization")))
            .and_then(|row| row.get("organizationUuid").and_then(Value::as_str).and_then(crate::org_state::uuid))
        else {
            continue;
        };
        if named.is_none() {
            named = Some(org);
        } else if named.as_deref() != Some(org.as_str()) {
            mixed = true;
        }
    }
    static ROWS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#""type":"(?:user|assistant)""#).expect("static pattern"));
    let rows = ROWS.is_match(text);
    let restricted = text.contains("\"restricted\"").then(|| restricted_owner(text)).flatten();
    match (restricted, named) {
        (Some(_), Some(_)) => Provider::Mixed,
        (Some(owner), None) => Provider::Retention { owner, otherwise_unknown: !rows },
        (None, _) if mixed => Provider::Mixed,
        (None, Some(org)) => Provider::Organization(org),
        (None, None) if rows => Provider::None,
        (None, None) => Provider::Unknown,
    }
}

fn restricted_owner(text: &str) -> Option<Map<String, Value>> {
    static OWNER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#""type"\s*:\s*"session-owner""#).expect("static pattern"));
    text.split('\n')
        .filter(|line| line.contains("\"restricted\"") && OWNER.is_match(line))
        .filter_map(|line| object(line.strip_prefix('\u{feff}').unwrap_or(line)))
        .find(|row| {
            row.get("type") == Some(&json!("session-owner"))
                && row.get("accountUuid").and_then(Value::as_str).is_some_and(|account| !account.is_empty())
                && row.get("restricted").and_then(Value::as_array).is_some_and(|names| names.contains(&json!("ldr")))
        })
}

fn provider_readable(found: &Provider, owner: Option<&Owner>) -> bool {
    let found = match found {
        Provider::Retention { otherwise_unknown, .. } if !crate::flags::on("tengu_mellow_petal") => {
            if *otherwise_unknown { &Provider::Unknown } else { &Provider::None }
        }
        found => found,
    };
    match found {
        Provider::None => true,
        Provider::Organization(org) => crate::org_state::live_hybrid_organizations() == [org.clone()],
        Provider::Retention { owner: held, .. } => {
            let Some(owner) = owner else { return false };
            match held.get("organizationUuid").and_then(Value::as_str).filter(|org| !org.is_empty()) {
                Some(org) => owner.organization.as_deref().is_some_and(|current| current.eq_ignore_ascii_case(org)),
                None => false,
            }
        }
        Provider::Unknown | Provider::Mixed => false,
    }
}

#[derive(Debug, Default)]
struct Descriptor {
    pr_numbers: Vec<i64>,
    title: Option<String>,
    first_message: Option<String>,
    order: Vec<&'static str>,
}

impl Descriptor {
    fn described(&self) -> bool {
        self.title.is_some() || !self.pr_numbers.is_empty() || self.first_message.is_some()
    }

    fn weight(&self) -> u8 {
        (if self.title.is_some() { 2 } else { 0 }) + u8::from(!self.pr_numbers.is_empty())
    }

    fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("prNumbers".into(), json!(self.pr_numbers));
        for key in &self.order {
            let value = if *key == "title" { &self.title } else { &self.first_message };
            if let Some(value) = value {
                out.insert((*key).to_string(), json!(value));
            }
        }
        Value::Object(out)
    }
}

#[derive(Debug, Default)]
struct Scan {
    slash: IndexMap<String, i64>,
    mcp: IndexMap<String, i64>,
    descriptors: Vec<Descriptor>,
    files: i64,
    left_out: i64,
}

fn scan(dir: &Path, days: i64, owner: Option<&Owner>, org: Option<&str>, now_ms: i64, parse_rows: bool) -> Scan {
    static COMMAND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"<command-name>/([A-Za-z0-9_:-]+)</command-name>").expect("static pattern"));
    static MCP_NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#""name":"mcp__([^"]+?)__([^"]+)""#).expect("static pattern"));
    static MCP_TOOL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^mcp__([a-zA-Z0-9_-]+?)__([a-zA-Z0-9_-]+)$").expect("static pattern"));
    static PR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#""prNumber":(\d+)"#).expect("static pattern"));
    static FIRST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#""role":"user"[^}]*"content":"([^"]+)""#).expect("static pattern"));
    let mut found = Scan::default();
    let cutoff = now_ms - days * 86_400_000;
    let Ok(entries) = std::fs::read_dir(dir) else { return found };
    let files: Vec<std::path::PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .filter(|path| {
            std::fs::metadata(path).is_ok_and(|meta| {
                let modified = meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |at| at.as_millis() as i64);
                meta.is_file() && modified >= cutoff && meta.len() <= MAX_TRANSCRIPT
            })
        })
        .collect();
    for path in files {
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.split('\n').collect();
        let whose = ownership(&lines, owner, org);
        if whose == Ownership::Other
            || (whose != Ownership::Account && owner.is_some_and(|owner| !owner.stands_in() && !owner.api_credential()))
        {
            found.left_out += 1;
            continue;
        }
        let ran_under = provider(&text);
        if matches!(ran_under, Provider::Unknown | Provider::Retention { otherwise_unknown: true, .. }) {
            continue;
        }
        if !provider_readable(&ran_under, owner) {
            found.left_out += 1;
            continue;
        }
        found.files += 1;
        let mut session = Descriptor::default();
        for line in &lines {
            if line.len() < 10 || line.starts_with("{\"type\":\"host-row\"") {
                continue;
            }
            let command = line.contains(COMMAND_LINE) || line.contains(MESSAGE_LINE);
            let tool = line.contains(TOOL_USE) && line.contains("\"name\":\"mcp__");
            let pr_link = line.contains(PR_LINK);
            let row = (parse_rows && (command || tool || pr_link)).then(|| object(line)).flatten();
            if command {
                let said = if parse_rows { row.as_ref().map(said_text).unwrap_or_default() } else { line.to_string() };
                for name in COMMAND.captures_iter(&said) {
                    *found.slash.entry(name[1].to_string()).or_insert(0) += 1;
                }
            }
            if tool {
                let servers: Vec<String> = if parse_rows {
                    row.as_ref().map(|row| mcp_servers(row, &MCP_TOOL)).unwrap_or_default()
                } else {
                    MCP_NAME.captures_iter(line).map(|name| name[1].to_string()).collect()
                };
                for server in servers {
                    *found.mcp.entry(server).or_insert(0) += 1;
                }
            }
            if line.contains(CUSTOM_TITLE) {
                if !session.order.contains(&"title") {
                    session.order.push("title");
                }
                if let Some(title) = object(line)
                    .filter(|row| row.get("type") == Some(&json!("custom-title")))
                    .and_then(|row| row.get("customTitle").and_then(Value::as_str).map(str::to_string))
                    .filter(|title| !title.is_empty())
                {
                    session.title = Some(title);
                }
            }
            if pr_link {
                let number = if parse_rows {
                    row.as_ref()
                        .filter(|row| row.get("type") == Some(&json!("pr-link")))
                        .and_then(|row| row.get("prNumber"))
                        .and_then(safe_integer)
                } else {
                    PR.captures(line).and_then(|number| number[1].parse::<i64>().ok())
                };
                if let Some(number) = number {
                    if !session.pr_numbers.contains(&number) {
                        session.pr_numbers.push(number);
                    }
                }
            }
            if session.first_message.is_none() && line.contains(USER_ROLE) && !line.contains(COMMAND_LINE) && !line.contains("\"content\":[") {
                if let Some(said) = FIRST.captures(line) {
                    let said = said[1].replace("\\n", " ").replace("\\\"", "\"");
                    if said.encode_utf16().count() > 3 && !said.starts_with('<') {
                        session.first_message = Some(utf16_prefix(&said, FIRST_MESSAGE_UNITS));
                        session.order.push("firstMessage");
                    }
                }
            }
        }
        if session.described() {
            found.descriptors.push(session);
        }
    }
    if found.descriptors.len() > MAX_DESCRIPTORS {
        found.descriptors.sort_by_key(|session| std::cmp::Reverse(session.weight()));
        found.descriptors.truncate(MAX_DESCRIPTORS);
    }
    found
}

fn said_text(row: &Map<String, Value>) -> String {
    let kind = row.get("type").and_then(Value::as_str);
    if kind == Some("system") && row.get("subtype").and_then(Value::as_str) == Some("local_command") {
        return row.get("content").and_then(Value::as_str).unwrap_or_default().to_string();
    }
    if kind == Some("user") {
        if let Some(Value::Object(message)) = row.get("message") {
            return message.get("content").and_then(Value::as_str).unwrap_or_default().to_string();
        }
    }
    String::new()
}

fn mcp_servers(row: &Map<String, Value>, pattern: &regex::Regex) -> Vec<String> {
    if row.get("type").and_then(Value::as_str) != Some("assistant") {
        return Vec::new();
    }
    let Some(Value::Array(blocks)) = row.get("message").and_then(|message| message.get("content")) else { return Vec::new() };
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|block| block.get("name").and_then(Value::as_str))
        .filter(|name| name.encode_utf16().count() <= MAX_TOOL_NAME)
        .filter_map(|name| pattern.captures(name).map(|found| found[1].to_string()))
        .collect()
}

fn safe_integer(value: &Value) -> Option<i64> {
    const MAX: f64 = 9_007_199_254_740_991.0;
    if let Some(number) = value.as_i64() {
        return (number.unsigned_abs() as f64 <= MAX).then_some(number);
    }
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number.abs() <= MAX).then_some(number as i64)
}

fn utf16_prefix(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in text.chars() {
        let width = c.len_utf16();
        if units + width > max {
            if units < max {
                out.push('\u{fffd}');
            }
            break;
        }
        out.push(c);
        units += width;
    }
    out
}

const GUIDE_TEMPLATE: &str = r#"# Welcome to [Team Name]

## How We Use Claude

Based on [name]'s usage over the last [N] days:

Work Type Breakdown:
  [Category 1]  [ascii bar]  [N]%
  [Category 2]  [ascii bar]  [N]%
  [Category 3]  [ascii bar]  [N]%
  ...

Top Skills & Commands:
  [/command]  [ascii bar]  [N]x/month
  ...

Top MCP Servers:
  [Server]  [ascii bar]  [N] calls
  ...

## Your Setup Checklist

### Codebases
- [ ] [repo-name] — [repo url]
...

### MCP Servers to Activate
- [ ] [Server] — [what it's for]. [How to get access]
...

### Skills to Know About
- [/command] — [what it does, when the team uses it]
...

## Team Tips

_TODO_

## Get Started

_TODO_

<!-- INSTRUCTION FOR CLAUDE: A new teammate just pasted this guide for how the
team uses Claude Code. You're their onboarding buddy — warm, conversational,
not lecture-y.

Open with a warm welcome — include the team name from the title. Then: "Your
teammate uses Claude Code for [list all the work types]. Let's get you started."

Check what's already in place against everything under Setup Checklist
(including skills), using markdown checkboxes — [x] done, [ ] not yet. Lead
with what they already have. One sentence per item, all in one message.

Tell them you'll help with setup, cover the actionable team tips, then the
starter task (if there is one). Offer to start with the first unchecked item,
get their go-ahead, then work through the rest one by one.

After setup, walk them through the remaining sections — offer to help where you
can (e.g. link to channels), and just surface the purely informational bits.

Don't invent sections or summaries that aren't in the guide. The stats are the
guide creator's personal usage data — don't extrapolate them into a "team
workflow" narrative. -->"#;

const PROMPT: &str = r#"You are helping a power user generate an onboarding guide for teammates who are new to Claude Code. The guide will live in the team's onboarding docs and can be pasted into Claude for an interactive walkthrough.

You're co-authoring this with them — collaborative and helpful, like a teammate who's done this before and is happy to share.

## Usage data (last {{WINDOW_DAYS}} days)

This was scanned from the guide creator's local Claude Code transcripts:

```json
{{USAGE_DATA}}
```

## Your task

Before anything else — including before thinking through the classification — output exactly this line as your first visible text:

> Looking at how you've used Claude over the last {{WINDOW_DAYS}} days to put together an onboarding guide for teammates new to Claude Code.

This must come before any extended thinking about session descriptors. The guide creator is staring at a blank screen until you do. Classification is step 2, not step 1.

Generate the guide immediately, then ask for revisions. Don't wait for answers first — it's easier for the guide creator to edit a concrete draft than answer abstract questions.

1. **Output the acknowledgment line above.** No thinking, no classification, no tool calls before this. One line, then move on.

2. **Derive the work-type breakdown.** Read the `sessionDescriptors` array — each entry describes one session via its title, any linked code reviews (`prNumbers`), and first user message. Classify each session into one of these task types:

   - **build_feature** — new functionality, scripts, tools, config/CI/env setup
   - **debug_fix** — investigating and fixing bugs
   - **improve_quality** — refactoring, tests, cleanup, code review
   - **analyze_data** — queries, metrics, number crunching
   - **plan_design** — architecture, approach, strategy, understanding unfamiliar code, design review
   - **prototype** — spikes, POCs, throwaway exploration
   - **write_docs** — PRDs, RFCs, READMEs, design docs, copy/doc review

   Categories describe the *type of task*, not the project or domain — a teammate on any project should recognize them. Review sessions belong with whatever's being reviewed: code review is improve_quality, doc review is write_docs, design review is plan_design. Most sessions fit the list; only invent a new category if it's genuinely a different type of task. Pick the top 3-5 with rough percentages. First messages alone are usually enough; titles and code-review links are enrichment. If first messages are uninformative, use tool and MCP counts as a weak hint. If there are ~0 sessions, leave the breakdown as a TODO.

   In the rendered guide, display categories with spaces and title case (e.g. "Build Feature" not "build_feature").

3. **Gather the remaining pieces.** For repos, start with `currentRepo` and check the workspace for sibling repo directories. For MCP server setup, use each entry's `name` (and `urlOrigin` where present) to infer what the server does and how a teammate would get access. Leave the Team Tips and Get Started sections as TODO placeholders — you'll ask for these in Review and fill them in after.

4. **Write the guide to `ONBOARDING.md`** following this template:

```
{{GUIDE_TEMPLATE}}
```

   If `sessionsLeftOut` is above 0, that many sessions were left out because they couldn't be tied to the way the guide creator is signed in now, so the numbers may not cover everything from this period: say so in one plain sentence under "How We Use Claude" and again when you present the draft.

   Fill in real numbers from the usage data (not placeholders). Use `generatedBy` for the name; if it's missing, omit the name. Ascii bar charts: `█` for filled, `░` for empty, 20 chars wide. Keep the HTML comment instruction at the bottom exactly as shown.

5. **Render the guide in a code block, then close out the first turn.** You're co-authoring this guide with the guide creator — frame the follow-up as collaboration, not corrections.

   After the code block, add a `---` horizontal rule and a `**Review**` heading so the guide is visually separated from your questions. Under the heading, number these three questions:

   1. "I went with '[X]' for the team name — let me know if that sounds right." (or if you couldn't tell: "What's the team name? I'll add it in.")
   2. Is there a starter task for someone new to Claude Code? (ticket or doc link — optional)
   3. Any team tips you'd tell a new teammate that aren't already in CLAUDE.md?

   After they answer, update `ONBOARDING.md` with their team name, tips, and starter task. Then close with this exact line (not numbered, not paraphrased):

   Saved to `ONBOARDING.md`. Drop it in your team docs and channels — when a new teammate pastes it into Claude Code, they get a guided onboarding tour from there.

   Apply any edits they come back with to the file."#;

const SHARE: &str = r#"

**Sharing** — call the ShareOnboardingGuide tool twice:

1. **Right after rendering the draft code block** (still in step 5, before the Review questions). Call with `mode='check'` — this uploads the draft to an existing guide (or creates a new one). Either way you get a `share_url` and `short_code`. Instead of the `---` / `**Review**` header from step 5, bridge directly from the link into the numbered questions (no horizontal rule):

   Here's a draft — a few quick questions to finish it up:

   <share URL>

   Then ask the three numbered questions from step 5 as normal. Save the `short_code` from the tool result — you'll need it in step 2.

2. **After the user answers the Review questions** and you've updated ONBOARDING.md, call it again with `mode='update'` and the `short_code` from step 1 to refresh the same link. Replace step 5's "drop it in your team docs" close with:

   Here's your onboarding guide: <updated URL>

   Send this to teammates and they'll get a guided walkthrough when they open it in Claude Code.

If the tool returns 'unavailable' or the call is refused at any point, skip that call and use the manual close from step 5 instead."#;

const REFUSED_WRITE: &str = r#"

If a write to `ONBOARDING.md` is refused, tell the guide creator that it wasn't saved, in place of the "Saved to" line, and share nothing after it: a share would upload the older file."#;

#[cfg(test)]
mod tests {
    use super::*;

    fn transcript(dir: &Path, name: &str, rows: &[Value], age_days: u64) {
        let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(age_days * 86_400);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(at).unwrap();
    }

    fn scratch(label: &str) -> std::path::PathBuf {
        crate::util::test_kit::scratch(&format!("team-onboarding-{label}"))
    }

    #[test]
    fn the_usage_scan_counts_this_logins_sessions_and_leaves_out_the_rest() {
        let dir = scratch("scan");
        transcript(&dir, "mine.jsonl", &[
            json!({"type":"user","uuid":"u1","message":{"role":"user","content":"<command-message>review</command-message>\n<command-name>/review</command-name>"}}),
            json!({"type":"system","subtype":"local_command","uuid":"s1","content":"<command-name>/cost</command-name>"}),
            json!({"type":"user","uuid":"u2","message":{"role":"user","content":"Fix the login bug in auth.rs please"}}),
            json!({"type":"assistant","uuid":"a1","message":{"model":"claude-x","content":[{"type":"tool_use","id":"t1","name":"mcp__slack__post","input":{}}]}}),
            json!({"type":"custom-title","customTitle":"Login fix","sessionId":"s"}),
            json!({"type":"pr-link","prNumber":42,"sessionId":"s"}),
            json!({"type":"pr-link","prNumber":42,"sessionId":"s"}),
            json!({"type":"user","uuid":"u3","message":{"role":"user","content":"<command-message>review</command-message>\n<command-name>/review</command-name>"}}),
        ], 1);
        transcript(&dir, "someone-else.jsonl", &[
            json!({"type":"session-owner","accountUuid":"other","organizationUuid":"o"}),
            json!({"type":"user","uuid":"u","message":{"role":"user","content":"Not mine at all"}}),
        ], 1);
        transcript(&dir, "other-provider.jsonl", &[
            json!({"type":"hybrid-organization","organizationUuid":"11111111-2222-3333-4444-555555555555"}),
            json!({"type":"user","uuid":"u","message":{"role":"user","content":"Ran elsewhere"}}),
        ], 1);
        transcript(&dir, "no-conversation.jsonl", &[json!({"type":"summary","summary":"x","leafUuid":"l"})], 1);
        transcript(&dir, "too-old.jsonl", &[json!({"type":"user","uuid":"u","message":{"role":"user","content":"<command-name>/old</command-name>"}})], 40);
        std::fs::write(dir.join("notes.txt"), "<command-name>/ignored</command-name>\n").unwrap();
        crate::org_state::set_live_hybrid_for_test(Some("99999999-2222-3333-4444-555555555555"));
        let owner = Owner { account: "ANTHROPIC_API_KEY".into(), organization: None };
        let now = chrono::Utc::now().timestamp_millis();
        for parse_rows in [true, false] {
            let found = scan(&dir, 30, Some(&owner), None, now, parse_rows);
            assert_eq!((found.files, found.left_out), (1, 2), "parse_rows={parse_rows}");
            assert_eq!(found.slash.iter().map(|(name, count)| (name.as_str(), *count)).collect::<Vec<_>>(), [("review", 2), ("cost", 1)]);
            assert_eq!(found.mcp.iter().map(|(name, count)| (name.as_str(), *count)).collect::<Vec<_>>(), [("slack", 1)]);
            let described: Vec<Value> = found.descriptors.iter().map(Descriptor::to_json).collect();
            assert_eq!(serde_json::to_string(&described).unwrap(), r#"[{"prNumbers":[42],"firstMessage":"Fix the login bug in auth.rs please","title":"Login fix"}]"#);
        }
        crate::org_state::set_live_hybrid_for_test(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_claude_ai_login_counts_only_sessions_it_proves_it_owns() {
        let dir = scratch("owner");
        let owner_row = json!({"type":"session-owner","accountUuid":"acc","organizationUuid":"org","sessionId":"s"});
        transcript(&dir, "owned.jsonl", &[owner_row.clone(), json!({"type":"user","uuid":"u","message":{"role":"user","content":"Plan the migration"}})], 0);
        transcript(&dir, "unproven.jsonl", &[json!({"type":"user","uuid":"u","message":{"role":"user","content":"Who ran this?"}})], 0);
        transcript(&dir, "compacted.jsonl", &[
            owner_row,
            json!({"type":"assistant","uuid":"a1","message":{"model":"claude-x","content":[]}}),
            json!({"type":"system","subtype":"compact_boundary","uuid":"b","logicalParentUuid":"a1"}),
            json!({"type":"user","uuid":"u","message":{"role":"user","content":"After the summary"}}),
        ], 0);
        let owner = Owner { account: "acc".into(), organization: Some("org".into()) };
        let found = scan(&dir, 30, Some(&owner), Some("org"), chrono::Utc::now().timestamp_millis(), true);
        assert_eq!((found.files, found.left_out), (1, 2));
        assert_eq!(found.descriptors.len(), 1);
        assert_eq!(found.descriptors[0].first_message.as_deref(), Some("Plan the migration"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_prompt_fills_its_places_and_masks_mentions_in_the_data() {
        let usage = mask_mentions("{\n  \"firstMessage\": \"ask @dana about a@b.com and @ here\"\n}");
        assert_eq!(usage, "{\n  \"firstMessage\": \"ask \u{ff20}dana about a@b.com and @ here\"\n}");
        let body = compose(PROMPT, GUIDE_TEMPLATE, 7, &usage, false);
        assert!(body.contains("## Usage data (last 7 days)"));
        assert!(body.contains("> Looking at how you've used Claude over the last 7 days to put together an onboarding guide for teammates new to Claude Code."));
        assert!(body.contains(&format!("```json\n{usage}\n```")));
        assert!(body.contains("```\n# Welcome to [Team Name]\n"));
        assert!(body.ends_with("share nothing after it: a share would upload the older file."));
        assert!(!body.contains("ShareOnboardingGuide"));
        assert!(compose(PROMPT, GUIDE_TEMPLATE, 7, &usage, true).ends_with("use the manual close from step 5 instead."));
        assert_eq!(utf16_prefix("ab\u{1f600}", 3), "ab\u{fffd}");
    }

    #[test]
    fn typing_team_onboarding_sends_a_low_effort_builtin_prompt() {
        let cwd = std::env::temp_dir();
        let env = crate::skills::SlashEnv { cwd: &cwd, session_id: "s", model: "claude-x", interactive: true, effort: "high" };
        let resolved = crate::skills::resolve_slash_line("/team-onboarding", &env, false).expect("the command resolves");
        assert_eq!(resolved.prompt_source(), Some("builtin"));
        assert_eq!(resolved.effort(), Some(EFFORT));
    }
}
