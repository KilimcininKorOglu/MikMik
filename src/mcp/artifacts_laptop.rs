use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde_json::{json, Value};

use super::ServerConfig;
use crate::api::ToolDef;

pub(crate) const SERVER: &str = "claude-artifacts";
const PATH: &str = "/api/artifacts/mcp";
const DISPLAY_NAME: &str = "Claude Artifacts";
const BETA: &str = "oauth-2025-04-20";
const PUBLISH_VERSION: &str = "publish_version";
const BUILT_IN: [&str; 4] = ["Artifact", "ArtifactComments", "ArtifactData", "ArtifactCheck"];
const COMMENT_TOOLS: [&str; 2] = ["read_comments", "reply_shared_comment"];
const ASKS: [&str; 3] = ["delete_asset", "delete_artifact", "read_shared_artifact"];
const TOOL_FAMILY: [(&str, &str); 45] = [
    ("publish_version", "Artifact"), ("edit_version", "Artifact"), ("publish_files", "Artifact"),
    ("authorize_upload", "Artifact"), ("copy_file", "Artifact"), ("create_from_type", "Artifact"),
    ("list_types", "Artifact"), ("describe_type", "Artifact"), ("declare_capabilities", "Artifact"),
    ("describe_capabilities", "Artifact"), ("read_declaration", "Artifact"), ("get_artifact", "Artifact"),
    ("read_artifact", "Artifact"), ("read_shared_artifact", "Artifact"), ("list_artifacts", "Artifact"),
    ("delete_artifact", "Artifact"), ("pin_artifact", "Artifact"), ("unpin_artifact", "Artifact"),
    ("guide", "Artifact"), ("list_files", "Artifact"), ("read_file", "Artifact"), ("upload_asset", "Artifact"),
    ("list_assets", "Artifact"), ("read_asset", "Artifact"), ("copy_asset", "Artifact"), ("delete_asset", "Artifact"),
    ("read_comments", "ArtifactComments"), ("reply_comment", "ArtifactComments"),
    ("reply_shared_comment", "ArtifactComments"), ("resolve_comment", "ArtifactComments"),
    ("watch", "ArtifactComments"), ("unwatch", "ArtifactComments"),
    ("db_get", "ArtifactData"), ("db_list", "ArtifactData"), ("db_query", "ArtifactData"), ("db_write", "ArtifactData"),
    ("db_write_files", "ArtifactData"), ("db_str_replace", "ArtifactData"), ("db_usage", "ArtifactData"),
    ("db_whoami", "ArtifactData"), ("db_profiles", "ArtifactData"), ("db_rules_get", "ArtifactData"),
    ("emulator_caller_answers", "Artifact"), ("emulator_files", "Artifact"), ("emulator_type_files", "Artifact"),
];

const REFUSAL_CLOUD: &str = "Artifacts request not sent: this session can no longer use Artifacts. A permission rule or policy stops it, or its own token no longer works.";
const REFUSAL_TERMINAL: &str = "Artifacts request not sent: this session can no longer use Artifacts with its login. In a terminal, check /login, /permissions and /config.";

const NOTICE_TASK_TYPE: &str = "artifact-watch-lifecycle";

const WAITING: [&str; 2] = ["artifact_tool_off", "org_policy_cache_miss"];
const RETRY_BASE_MS: f64 = 10_000.0;
const RETRY_FLOOR_MS: f64 = 5_000.0;
const RETRY_CAP_MS: f64 = 600_000.0;
const RETRY_IDLE: Duration = Duration::from_millis(60_000);
const RETRY_NOTICE_AFTER: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Notice {
    DenyRule,
    Login,
}

impl Notice {
    fn summary(self) -> &'static str {
        match self {
            Notice::DenyRule => "Artifacts unavailable under a deny rule. Check /permissions.",
            Notice::Login => "Artifacts unavailable for this login. Try a restart.",
        }
    }

    fn event(self) -> String {
        match self {
            Notice::DenyRule => format!("The MCP server {SERVER} is not connected, and a deny rule on its tools keeps the built-in Artifact tool off. This session has no Artifact tools until the server connects again, the rule is removed or Claude Code restarts. If the user asks for an artifact, tell them so. In a terminal, they can check /mcp, /login, and /permissions."),
            Notice::Login => format!("The login changed earlier in this session, which has no working Artifact tools now. They may come back once the MCP server {SERVER} connects for this login, or after a restart of Claude Code. If the user asks for an artifact, tell them so."),
        }
    }

    fn text(self) -> String {
        format!(
            "<task-notification>\n<task-type>{NOTICE_TASK_TYPE}</task-type>\n<summary>{}</summary>\n<event>{}</event>\n</task-notification>",
            self.summary(),
            self.event()
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Skip {
    reason: String,
    part: Option<&'static str>,
}

impl Skip {
    fn new(reason: &str, part: Option<&'static str>) -> Self {
        Skip { reason: reason.to_string(), part }
    }

    fn line(&self) -> String {
        let part = match self.part {
            Some("growthbook_off") => Some("feature_flag_off"),
            other => other,
        };
        format!("Artifacts MCP server not added: {}{}", self.reason, part.map(|part| format!(" ({part})")).unwrap_or_default())
    }
}

#[derive(Clone, Debug, Default)]
struct Ground {
    remote: bool,
    desktop_host: bool,
    share_action: bool,
    fixed: Option<&'static str>,
    bare_or_safe: bool,
    artifact_off: Option<&'static str>,
    artifact_denied: Option<&'static str>,
    org_policy: Option<&'static str>,
    egress_blocked: bool,
    base: String,
    name_taken: bool,
    hook_names_artifact: bool,
}

fn decide(ground: &Ground) -> Result<String, Skip> {
    if ground.remote {
        return Err(Skip::new("remote_session", None));
    }
    if ground.desktop_host {
        return Err(Skip::new("desktop_host", None));
    }
    if ground.share_action {
        return Err(Skip::new("desktop_share_action", None));
    }
    if let Some(part) = ground.fixed {
        return Err(Skip::new("managed_or_strict_mcp_config", Some(part)));
    }
    if ground.bare_or_safe {
        return Err(Skip::new("safe_or_bare_mode", None));
    }
    if let Some(part) = ground.artifact_off {
        return Err(Skip::new("artifact_tool_off", Some(part)));
    }
    if let Some(part) = ground.artifact_denied {
        return Err(Skip::new("artifact_tool_denied", Some(part)));
    }
    if let Some(kind) = ground.org_policy {
        return Err(Skip::new(&format!("org_policy_{kind}"), None));
    }
    if ground.egress_blocked {
        return Err(Skip::new("essential_traffic_or_3p", None));
    }
    let Some(origin) = first_party_origin(&ground.base) else {
        return Err(Skip::new("base_not_first_party", None));
    };
    if ground.name_taken {
        return Err(Skip::new("name_taken", None));
    }
    if ground.hook_names_artifact {
        return Err(Skip::new("hook_names_artifact", None));
    }
    Ok(format!("{origin}{PATH}"))
}

fn first_party_origin(base: &str) -> Option<String> {
    let url = reqwest::Url::parse(base).ok()?;
    let bare = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none_or(str::is_empty)
        && url.fragment().is_none_or(str::is_empty);
    (bare && url.host_str() == Some("api.anthropic.com") && url.port().is_none()).then(|| "https://api.anthropic.com".to_string())
}

fn entry_config(url: String, inherited: Option<&serde_json::Map<String, Value>>, cloud: bool, bridge_child: bool) -> ServerConfig {
    let mut permissions = serde_json::Map::new();
    for tool in ASKS {
        permissions.insert(tool.to_string(), json!("ask"));
    }
    if let Some(inherited) = inherited {
        permissions.extend(inherited.clone());
    }
    if cloud || bridge_child {
        permissions.insert("read_shared_artifact".to_string(), json!("blocked"));
    }
    if bridge_child {
        permissions.insert("delete_asset".to_string(), json!("blocked"));
    }
    ServerConfig {
        kind: Some("http".to_string()),
        url: Some(url),
        headers: BTreeMap::from([("anthropic-beta".to_string(), BETA.to_string())]),
        extra: BTreeMap::from([
            ("scope".to_string(), json!("dynamic")),
            ("displayName".to_string(), json!(DISPLAY_NAME)),
            ("toolPermissions".to_string(), Value::Object(permissions)),
        ]),
        ..ServerConfig::default()
    }
}

fn env_set(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty())
}

fn cloud() -> bool {
    let byoc = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") && crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Ok("byoc");
    let bridge = crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Ok("bridge");
    !byoc
        && (crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
            || env_set("CLAUDE_CODE_REMOTE_SESSION_ID")
            || env_set("CLAUDE_CODE_SESSION_ACCESS_TOKEN") && !bridge)
}

fn bridge_child() -> bool {
    let bridge = crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Ok("bridge");
    crate::env_registry::env_bool("CLAUDE_CODE_BRIDGE_CHILD_HELD_TO_AUTO") || crate::env_registry::env_bool("CLAUDE_CODE_BRIDGE_CHILD_ARTIFACT") && !bridge
}

fn desktop_entrypoint() -> bool {
    matches!(crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(), Ok("claude-desktop" | "claude-desktop-3p" | "local-agent"))
}

fn org_policy() -> Option<&'static str> {
    use crate::policy_limits::DenyKind;
    crate::policy_limits::deny_kind("allow_cobalt_plinth").map(|kind| match kind {
        DenyKind::OrgDenied => "org_denied",
        DenyKind::CacheMiss => "cache_miss",
        DenyKind::RouteMissing => "route_missing",
        DenyKind::Latched => "latched",
    })
}

fn egress_blocked() -> bool {
    crate::tips::provider() != "firstParty" || crate::config::essential_traffic_only()
}

fn tools_list_leaves_out_artifact(args: &[String]) -> bool {
    let mut named = None::<Vec<String>>;
    let mut args = args.iter().take_while(|arg| *arg != "--").peekable();
    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--tools=") {
            named.get_or_insert_with(Vec::new).push(value.to_string());
        } else if arg == "--tools" {
            let list = named.get_or_insert_with(Vec::new);
            while let Some(value) = args.next_if(|value| !(value.starts_with('-') && value.len() > 1)) {
                list.push(value.clone());
            }
        }
    }
    let Some(named) = named else { return false };
    let joined = named.join(",");
    joined.trim() != "default"
        && !joined
            .split([',', ' '])
            .map(str::trim)
            .any(|name| crate::editor_permissions::current_tool_name(name) == BUILT_IN[0])
}

fn matcher_covers(pattern: Option<&str>, tool: &str) -> bool {
    let Some(pattern) = pattern.filter(|pattern| !pattern.is_empty() && *pattern != "*") else {
        return true;
    };
    if pattern.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'|' | b',' | b' ' | b'-')) {
        return pattern
            .split(['|', ','])
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .any(|name| crate::editor_permissions::current_tool_name(name) == tool);
    }
    regex::Regex::new(pattern).is_ok_and(|regex| regex.is_match(tool))
}

fn hooks_name_artifact(hooks: &crate::config::Hooks) -> bool {
    let catch_all = ["NoToolHasThisName".to_string(), format!("mcp__{SERVER}__{PUBLISH_VERSION}")];
    [&hooks.pre_tool_use, &hooks.permission_request].into_iter().flatten().any(|group| {
        let covers = |tool: &str| matcher_covers(group.matcher.as_deref(), tool);
        if !BUILT_IN.iter().any(|tool| covers(tool)) {
            return false;
        }
        let fits_all = catch_all.iter().all(|tool| covers(tool));
        group.hooks.iter().any(|hook| {
            hook.kind != "callback"
                && (!fits_all
                    || hook.if_condition.as_deref().is_some_and(|rule| {
                        let rule = crate::permissions::Rule::parse(rule);
                        BUILT_IN.contains(&crate::editor_permissions::current_tool_name(&rule.tool))
                    }))
        })
    })
}

fn ground(servers: &BTreeMap<String, ServerConfig>, hooks: &crate::config::Hooks) -> Ground {
    let remote_kind = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE");
    let policy = super::policy::Policy::current();
    let artifact_denied = if super::tool_denied(BUILT_IN[0]) {
        Some("deny_rule")
    } else if tools_list_leaves_out_artifact(crate::argv_fast::effective_args()) {
        Some("tools_list")
    } else {
        None
    };
    Ground {
        remote: remote_kind || cloud(),
        desktop_host: desktop_entrypoint() && !crate::env_registry::env_bool("CLAUDE_CODE_HOST_GUARDS_ARTIFACTS_MCP"),
        share_action: crate::env_registry::env_tri("CLAUDE_CODE_ARTIFACT_SHARE") == Some(true) && desktop_entrypoint(),
        fixed: if super::strict_config() {
            Some("strict_mcp_config")
        } else if policy.exclusive() {
            Some("managed_mcp_config")
        } else {
            None
        },
        bare_or_safe: crate::config::bare_session() || crate::config::safe_mode(),
        artifact_off: crate::tools::artifact::off_part(),
        artifact_denied,
        org_policy: org_policy(),
        egress_blocked: egress_blocked(),
        base: crate::oauth::endpoints().map(|endpoints| endpoints.base_api_url).unwrap_or_else(|_| "https://api.anthropic.com".to_string()),
        name_taken: servers.contains_key(SERVER),
        hook_names_artifact: hooks_name_artifact(hooks),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Login {
    token: Option<String>,
    plan: Option<String>,
    account: Option<String>,
    has_saved_ids: bool,
}

#[derive(Clone, Debug, Default)]
struct Bound {
    login: Login,
    not_yet_served: bool,
    left_by: Option<&'static str>,
}

fn follows_account() -> bool {
    crate::config::growthbook_gate("tengu_virtual_planet")
}

fn moved(bound: &Bound, now: &Login, stored: bool, follows: bool) -> Option<&'static str> {
    let saved = &bound.login;
    if bound.not_yet_served
        && now.token.is_some()
        && now.token != saved.token
        && !(saved.has_saved_ids && now.has_saved_ids && now.account == saved.account)
    {
        return Some("token");
    }
    if now.account.is_none() || now.account == saved.account || !follows {
        return None;
    }
    if saved.has_saved_ids && now.has_saved_ids {
        return Some("ids");
    }
    if now.token.is_none() || now.token == saved.token {
        return None;
    }
    if now.has_saved_ids || !stored {
        return Some("record");
    }
    (saved.plan.is_some() && now.plan.is_some() && now.plan != saved.plan).then_some("plan")
}

fn field(value: Option<&Value>, key: &str) -> Option<String> {
    value.and_then(|value| value.get(key)).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string)
}

fn account_key() -> Option<String> {
    crate::cloud::claude_ai_token()?;
    let saved = crate::config::global_oauth_account();
    let (account, organization) = match field(saved.as_ref(), "accountUuid") {
        Some(account) => (account, field(saved.as_ref(), "organizationUuid")),
        None => {
            let account = crate::runtime_env::var("CLAUDE_CODE_ACCOUNT_UUID").ok().filter(|account| !account.is_empty())?;
            (account, crate::runtime_env::var("CLAUDE_CODE_ORGANIZATION_UUID").ok().filter(|org| !org.is_empty()))
        }
    };
    Some(format!("{account}|{}", organization.as_deref().unwrap_or("undefined")).to_lowercase())
}

fn current_login() -> (Login, bool) {
    let env_token = env_set("CLAUDE_CODE_OAUTH_TOKEN");
    let stored = crate::oauth::load();
    let stored_login = !env_token && stored.is_some();
    let token = crate::cloud::claude_ai_token().map(|token| {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(format!("Bearer {token}"));
        digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>()
    });
    let saved = crate::config::global_oauth_account();
    let account = account_key().filter(|_| stored_login || env_token);
    let has_saved_ids = stored_login
        && stored.as_ref().is_some_and(|stored| stored.organization_uuid.is_some())
        && field(saved.as_ref(), "accountUuid").is_some();
    let plan = stored.filter(|_| stored_login).and_then(|stored| stored.subscription_type);
    (Login { token, plan, account, has_saved_ids }, stored_login)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    NotAsked,
    NoneYet,
    Unreadable,
    PolicyRemoved,
    Served,
    NotServed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Connection {
    status: String,
    not_served: bool,
}

impl Connection {
    fn serving(&self) -> bool {
        !self.not_served && matches!(self.status.as_str(), "connected" | "cached")
    }

    fn gone_reason(entry: Option<&Connection>) -> Option<&'static str> {
        let Some(entry) = entry else { return Some("entry_gone") };
        if entry.not_served {
            return Some("entry_not_served");
        }
        match entry.status.as_str() {
            "failed" => Some("entry_failed"),
            "needs-auth" => Some("entry_needs_auth"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct View {
    entry: Option<Connection>,
    tools: Vec<String>,
    cloud: bool,
    deny_rule: bool,
    withheld: bool,
    policy_allows: bool,
    logged_in: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cut {
    entry_tools: bool,
    built_in: bool,
}

#[derive(Clone, Debug, Default)]
enum Later {
    #[default]
    Closed,
    Waiting,
    Built(ServerConfig),
}

#[derive(Debug, Default)]
struct State {
    built: Option<String>,
    bound: Option<Bound>,
    session: Option<Bound>,
    ever_served: Option<bool>,
    login_moved: bool,
    hidden: bool,
    told: Option<Notice>,
    pending: Option<String>,
    later: Later,
    logins: (u64, Option<String>),
    builds: u32,
    watching: bool,
    attempts: u32,
    armed: bool,
    closed: bool,
    hooks: Option<crate::config::Hooks>,
}

static STATE: parking_lot::Mutex<State> = parking_lot::Mutex::new(State {
    built: None,
    bound: None,
    session: None,
    ever_served: None,
    login_moved: false,
    hidden: false,
    told: None,
    pending: None,
    later: Later::Closed,
    logins: (0, None),
    builds: 0,
    watching: false,
    attempts: 0,
    armed: false,
    closed: false,
    hooks: None,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Retry {
    Backoff(u32),
    Idle,
}

impl Retry {
    fn delay(self, unit: f64) -> Duration {
        match self {
            Retry::Idle => RETRY_IDLE,
            Retry::Backoff(attempt) => {
                let ceiling = (RETRY_BASE_MS * 2f64.powi(attempt.min(30) as i32)).min(RETRY_CAP_MS);
                let floor = RETRY_FLOOR_MS.min(ceiling);
                Duration::from_millis((floor + unit * (ceiling - floor)).floor() as u64)
            }
        }
    }
}

#[derive(Clone, Debug)]
enum Step {
    Idle,
    Install(ServerConfig),
    Rebuild(ServerConfig),
    LaterBuild,
}

#[derive(Clone, Debug, Default)]
struct Watch {
    view: View,
    now: Login,
    stored: bool,
    follows: bool,
    configured: Option<ServerConfig>,
    ours: bool,
    held: bool,
    configured_blocked: bool,
    hooks_name: bool,
    artifact_on: bool,
    account: Option<String>,
}

impl State {
    fn never_served(&mut self, entry: Option<&Connection>) -> bool {
        if let Some(entry) = entry {
            match entry.status.as_str() {
                "connected" | "cached" => self.ever_served = Some(true),
                "pending" => {}
                _ => {
                    self.ever_served.get_or_insert(false);
                }
            }
        }
        self.ever_served == Some(false)
    }

    fn compare(&mut self, entry: bool, now: &Login, stored: bool, follows: bool) -> Option<&'static str> {
        let never_served = self.ever_served == Some(false);
        let State { bound, session, login_moved, logins, .. } = self;
        let bound = if entry { bound.as_mut()? } else { session.as_mut()? };
        if let (Some(left), true) = (bound.left_by, follows) {
            return Some(left);
        }
        let moved = moved(bound, now, stored, follows);
        if moved.is_some() || now.token.is_none() {
            if let (Some(how), None) = (moved, bound.left_by) {
                bound.left_by = Some(how);
                *login_moved |= !never_served;
            }
            return moved;
        }
        if now.has_saved_ids && !bound.login.has_saved_ids {
            if now.token == bound.login.token && logins.1 == bound.login.account {
                logins.1.clone_from(&now.account);
            }
            bound.login.account.clone_from(&now.account);
            bound.login.has_saved_ids = true;
        }
        let plan = |a: &Option<String>, b: &Option<String>| a.clone().or_else(|| b.clone());
        if now.has_saved_ids || plan(&bound.login.plan, &now.plan) == plan(&now.plan, &bound.login.plan) {
            bound.login.token.clone_from(&now.token);
            bound.login.plan = plan(&now.plan, &bound.login.plan);
        }
        None
    }

    fn rebind_session(&mut self, now: &Login, stored: bool, follows: bool) -> bool {
        match self.compare(false, now, stored, follows) {
            None => false,
            Some("unreadable") => true,
            Some(_) => {
                self.session = Some(Bound { login: now.clone(), ..Bound::default() });
                true
            }
        }
    }

    fn bind(&mut self, url: String, rebuild: bool, now: &Login, stored: bool, follows: bool) {
        self.builds += 1;
        self.rebind_session(now, stored, follows);
        let not_yet_served = rebuild && self.bound.as_ref().is_some_and(|bound| bound.left_by.is_some() || bound.not_yet_served);
        self.bound = Some(Bound { login: now.clone(), not_yet_served, left_by: None });
        if self.session.is_none() {
            self.session = Some(Bound { login: now.clone(), ..Bound::default() });
        }
        self.built = Some(url);
    }

    fn answer(&mut self, view: &View, now: &Login, stored: bool, follows: bool) -> Answer {
        let entry = view.entry.is_some() && self.bound.is_some();
        let moved = self.compare(entry, now, stored, follows);
        if self.never_served(view.entry.as_ref()) && !self.login_moved {
            return Answer::NotAsked;
        }
        if let (Some(how), true) = (moved, follows) {
            self.login_moved |= how != "unreadable";
            return if how == "unreadable" { Answer::Unreadable } else { Answer::NoneYet };
        }
        let connected = view.entry.as_ref().is_some_and(|entry| entry.status == "connected");
        if connected {
            if let Some(bound) = self.bound.as_mut() {
                bound.not_yet_served = false;
            }
        }
        if !self.login_moved || !follows {
            return Answer::NotAsked;
        }
        let Some(entry) = view.entry.as_ref() else {
            return if view.policy_allows { Answer::NoneYet } else { Answer::PolicyRemoved };
        };
        if connected {
            return Answer::Served;
        }
        if entry.not_served { Answer::NotServed } else { Answer::NoneYet }
    }

    fn barred_for_login(&mut self, view: &View, now: &Login, stored: bool, follows: bool) -> bool {
        match self.answer(view, now, stored, follows) {
            Answer::NotServed => bridge_child(),
            answer => answer != Answer::NotAsked && answer != Answer::PolicyRemoved,
        }
    }

    fn tell(&mut self, notice: Option<Notice>) {
        if self.told == notice {
            return;
        }
        self.told = notice;
        self.pending = notice.map(Notice::text);
    }

    fn assemble(&mut self, view: &View, now: &Login, stored: bool, follows: bool) -> Cut {
        let has_entry = view.entry.is_some();
        let barred = self.login_moved && self.barred_for_login(view, now, stored, follows);
        if barred {
            self.hidden = true;
            let answer = self.answer(view, now, stored, follows);
            if answer == Answer::Served {
                self.tell(None);
            }
            let status = view.entry.as_ref().map(|entry| entry.status.as_str());
            if answer == Answer::NotServed && view.logged_in && !view.withheld && !matches!(status, Some("disabled" | "pending")) {
                self.tell(Some(Notice::Login));
            }
        } else if !self.hidden {
            self.tell(None);
        } else {
            let reason = Connection::gone_reason(view.entry.as_ref());
            let kept_off = reason.is_some() && view.deny_rule;
            if view.entry.as_ref().is_none_or(|entry| entry.status != "pending") {
                self.tell((kept_off && !view.withheld).then_some(Notice::DenyRule));
            }
            if reason.is_some() && !kept_off {
                self.hidden = false;
            }
        }
        if !has_entry && !self.hidden {
            return Cut::default();
        }
        let comment_tools = COMMENT_TOOLS.iter().all(|tool| view.tools.iter().any(|name| name == tool));
        let stands_in = !view.cloud || self.hidden || comment_tools;
        let serving = view.entry.as_ref().is_some_and(Connection::serving);
        let entry_tools = match view.entry.as_ref() {
            Some(entry) if entry.not_served || view.withheld => true,
            _ => !(stands_in || !serving),
        };
        let kept_tools = !entry_tools && !view.tools.is_empty();
        if !self.hidden && kept_tools && stands_in && serving {
            self.hidden = true;
        }
        Cut { entry_tools, built_in: self.hidden || barred }
    }

    fn give_up(&mut self, view: &View, now: &Login, stored: bool, follows: bool) {
        let status = view.entry.as_ref().map(|entry| entry.status.as_str());
        if self.login_moved
            && self.barred_for_login(view, now, stored, follows)
            && view.logged_in
            && !view.withheld
            && !matches!(status, Some("disabled" | "pending"))
        {
            self.tell(Some(Notice::Login));
        }
    }

    fn entry_moved(&mut self, view: &View, now: &Login, stored: bool, follows: bool) -> bool {
        let moved = self.compare(true, now, stored, follows).is_some_and(|how| how != "unreadable");
        moved && !(self.never_served(view.entry.as_ref()) && !self.login_moved)
    }

    fn watch(&mut self, watch: &Watch) -> (Option<Retry>, Step) {
        self.rebind_session(&watch.now, watch.stored, watch.follows);
        let answer = self.answer(&watch.view, &watch.now, watch.stored, watch.follows);
        let connection = watch.view.entry.as_ref();
        let stale = answer == Answer::NoneYet
            && !self.armed
            && watch.ours
            && watch.configured.is_some()
            && connection.is_some_and(|entry| matches!(entry.status.as_str(), "failed" | "connected"))
            && !watch.configured_blocked;
        if answer != Answer::NoneYet {
            self.attempts = 0;
        }
        if self.attempts >= RETRY_NOTICE_AFTER || answer == Answer::NotServed {
            self.give_up(&watch.view, &watch.now, watch.stored, watch.follows);
        }
        let mut retry = None;
        if answer != Answer::NotAsked && !self.armed {
            let backoff = answer == Answer::Unreadable || answer == Answer::NoneYet && !watch.held;
            retry = Some(if backoff { Retry::Backoff(self.attempts) } else { Retry::Idle });
            self.armed = true;
            self.attempts += 1;
        }
        if self.closed {
            return (retry, Step::Idle);
        }
        if watch.configured.is_none() && connection.is_none() && answer == Answer::NoneYet {
            if let Later::Built(entry) = &self.later {
                return (retry, if watch.hooks_name { Step::Idle } else { Step::Install(entry.clone()) });
            }
        }
        if let Some(configured) = watch.configured.as_ref().filter(|_| !watch.held) {
            let moved = watch.ours && self.entry_moved(&watch.view, &watch.now, watch.stored, watch.follows);
            if moved || stale {
                return (retry, Step::Rebuild(configured.clone()));
            }
        }
        let completed = watch.account.is_some() && watch.account == self.logins.1;
        if watch.ours || matches!(self.later, Later::Closed) || !watch.artifact_on || !completed {
            return (retry, Step::Idle);
        }
        (retry, Step::LaterBuild)
    }
}

fn build(url: String, previous: Option<&ServerConfig>, now: &Login, stored: bool, follows: bool) -> Result<ServerConfig, Skip> {
    let inherited = previous.and_then(|previous| previous.extra.get("toolPermissions")).and_then(Value::as_object);
    let mut entry = entry_config(url.clone(), inherited, cloud(), bridge_child());
    let builds = STATE.lock().builds;
    if builds > 0 {
        entry.extra.insert("build".to_string(), json!(builds));
    }
    if previous.is_none() && super::policy::Policy::current().blocks(SERVER, &entry, super::policy::Scope::Dynamic, true) {
        return Err(Skip::new("org_mcp_policy", None));
    }
    STATE.lock().bind(url, previous.is_some(), now, stored, follows);
    Ok(entry)
}

pub(super) fn with_startup_entry(
    servers: &BTreeMap<String, ServerConfig>,
    hooks: &crate::config::Hooks,
) -> Option<BTreeMap<String, ServerConfig>> {
    {
        let mut state = STATE.lock();
        state.later = Later::Closed;
        state.hooks = Some(hooks.clone());
    }
    let (now, stored) = current_login();
    let built = decide(&ground(servers, hooks)).and_then(|url| build(url, None, &now, stored, follows_account()));
    let account = account_key();
    let entry = {
        let mut state = STATE.lock();
        match built {
            Ok(entry) => {
                state.logins = (0, account);
                Some(entry)
            }
            Err(skip) => {
                if WAITING.contains(&skip.reason.as_str()) {
                    state.later = Later::Waiting;
                    state.logins = (0, account);
                }
                crate::skills::debug_log_line(&skip.line());
                None
            }
        }
    };
    start_watch();
    let entry = entry?;
    super::server_order().lock().unwrap_or_else(|error| error.into_inner()).push((SERVER.to_string(), "dynamic".to_string()));
    let status = if super::disabled_for_project(SERVER) { "disabled" } else { "pending" };
    super::status_map().lock().unwrap_or_else(|error| error.into_inner()).insert(SERVER.to_string(), (status.to_string(), false, None));
    let mut servers = servers.clone();
    servers.insert(SERVER.to_string(), entry);
    Some(servers)
}

pub(super) fn owns(server: &str, url: &str) -> bool {
    server == SERVER && STATE.lock().built.as_deref() == Some(url)
}

fn barred_by_settings() -> bool {
    crate::tools::artifact::off_part().is_some() || org_policy().is_some() || super::tool_denied(BUILT_IN[0])
}

async fn bearer() -> Result<String, &'static str> {
    let token = if egress_blocked() {
        None
    } else {
        crate::oauth::refresh_stored(false).await;
        crate::cloud::claude_ai_token()
    };
    let (now, stored) = current_login();
    let follows = follows_account();
    let moved = STATE.lock().compare(true, &now, stored, follows).is_some() && follows;
    let refusal = if cloud() { REFUSAL_CLOUD } else { REFUSAL_TERMINAL };
    if moved || barred_by_settings() {
        return Err(refusal);
    }
    token.ok_or(refusal)
}

pub(super) async fn sign_headers(headers: &mut reqwest::header::HeaderMap) -> anyhow::Result<()> {
    let token = bearer().await.map_err(|refusal| anyhow::anyhow!(refusal))?;
    let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?;
    value.set_sensitive(true);
    headers.insert(reqwest::header::AUTHORIZATION, value);
    for (name, value) in crate::tools::artifact::mcp_frame_headers() {
        headers.insert(name, reqwest::header::HeaderValue::from_str(&value)?);
    }
    Ok(())
}

pub(super) async fn sign(mut request: reqwest::RequestBuilder) -> anyhow::Result<reqwest::RequestBuilder> {
    let token = bearer().await.map_err(|refusal| anyhow::anyhow!(refusal))?;
    let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?;
    value.set_sensitive(true);
    request = request.header(reqwest::header::AUTHORIZATION, value);
    for (name, value) in crate::tools::artifact::mcp_frame_headers() {
        request = request.header(name, value);
    }
    Ok(request)
}

fn family(tool: &str) -> Option<&'static str> {
    TOOL_FAMILY.iter().find(|(name, _)| *name == tool).map(|(_, family)| *family)
}

fn deny_rule_on_entry_tools() -> bool {
    let rules = super::TOOL_DENIALS.read();
    let prefix = format!("mcp__{SERVER}__");
    let mut names: Vec<String> = TOOL_FAMILY.iter().map(|(name, _)| name.to_string()).collect();
    names.extend(rules.iter().filter_map(|rule| rule.tool.strip_prefix(&prefix)).filter(|name| !name.is_empty()).map(str::to_string));
    rules.iter().any(|rule| {
        rule.source != "command"
            && !rule.denies_entire_tool("mcp__no-such-server__tool")
            && names.iter().any(|name| rule.denies_entire_tool(&format!("{prefix}{name}")) || family(name).is_some_and(|family| rule.denies_entire_tool(family)))
    })
}

fn view() -> Option<View> {
    let built = STATE.lock().built.clone()?;
    let ours = super::server_config(SERVER).is_some_and(|config| config.url.as_deref() == Some(built.as_str()));
    let entry = super::status_of(SERVER).filter(|_| ours).map(|status| {
        let not_served = status == "failed"
            && super::FAILURE_DETAILS.lock().get(SERVER).is_some_and(|(code, _)| code.as_deref() == Some("404"));
        Connection { status, not_served }
    });
    let tools = super::tool_map()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .filter(|(server, _)| server == SERVER)
        .map(|(_, tool)| tool.clone())
        .collect();
    let entry_config = entry_config(built, None, cloud(), bridge_child());
    Some(View {
        entry,
        tools,
        cloud: cloud(),
        deny_rule: deny_rule_on_entry_tools(),
        withheld: crate::tools::artifact::withholding_gate().is_some(),
        policy_allows: !super::policy::Policy::current().blocks(SERVER, &entry_config, super::policy::Scope::Dynamic, true),
        logged_in: crate::cloud::claude_ai_token().is_some(),
    })
}

pub(super) fn assemble(defs: &mut Vec<ToolDef>) {
    let Some(view) = view() else { return };
    let (now, stored) = current_login();
    let cut = STATE.lock().assemble(&view, &now, stored, follows_account());
    if cut.entry_tools {
        let prefix = format!("mcp__{SERVER}__");
        defs.retain(|def| !def.name.starts_with(&prefix));
    }
    if cut.built_in {
        defs.retain(|def| !BUILT_IN.contains(&def.name.as_str()));
    }
}

pub(crate) fn hidden() -> bool {
    STATE.lock().hidden
}

pub(crate) fn take_notice() -> Option<String> {
    STATE.lock().pending.take()
}

fn held() -> bool {
    super::status_of(SERVER).as_deref() == Some("disabled") || super::disabled_for_project(SERVER)
}

fn session_hooks() -> crate::config::Hooks {
    STATE.lock().hooks.clone().unwrap_or_default()
}

fn unit() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos()));
    (hasher.finish() >> 11) as f64 / (1u64 << 53) as f64
}

fn watch_now() -> Watch {
    let (now, stored) = current_login();
    let configured = super::server_config(SERVER);
    let ours = configured.as_ref().is_some_and(|config| owns(SERVER, config.url.as_deref().unwrap_or_default()));
    let configured_blocked = configured
        .as_ref()
        .is_some_and(|config| super::policy::Policy::current().blocks(SERVER, config, super::policy::Scope::Dynamic, true));
    let view = view().unwrap_or_else(|| View {
        cloud: cloud(),
        deny_rule: deny_rule_on_entry_tools(),
        withheld: crate::tools::artifact::withholding_gate().is_some(),
        policy_allows: true,
        logged_in: crate::cloud::claude_ai_token().is_some(),
        ..View::default()
    });
    Watch {
        view,
        now,
        stored,
        follows: follows_account(),
        configured,
        ours,
        held: held(),
        configured_blocked,
        hooks_name: hooks_name_artifact(&session_hooks()),
        artifact_on: crate::tools::artifact::off_part().is_none(),
        account: account_key(),
    }
}

fn install(entry: ServerConfig) {
    super::CONFIGURED_SERVERS.lock().insert(SERVER.to_string(), entry);
    {
        let mut order = super::server_order().lock().unwrap_or_else(|error| error.into_inner());
        if !order.iter().any(|(name, _)| name == SERVER) {
            order.push((SERVER.to_string(), "dynamic".to_string()));
        }
    }
    if super::disabled_for_project(SERVER) {
        super::mark_status(SERVER, "disabled");
        return;
    }
    super::mark_status(SERVER, "pending");
    tokio::spawn(async {
        let _ = super::reconnect_server(SERVER).await;
    });
}

fn rebuild(previous: ServerConfig) {
    let same = |config: &ServerConfig| serde_json::to_value(config).ok() == serde_json::to_value(&previous).ok();
    if !super::server_config(SERVER).is_some_and(|config| same(&config)) || held() || hooks_name_artifact(&session_hooks()) {
        return;
    }
    if barred_by_settings() {
        return;
    }
    let (now, stored) = current_login();
    let Ok(entry) = build(previous.url.clone().unwrap_or_default(), Some(&previous), &now, stored, follows_account()) else {
        return;
    };
    STATE.lock().later = Later::Built(entry.clone());
    install(entry);
}

fn later_build() {
    let servers = super::CONFIGURED_SERVERS.lock().clone();
    let decided = decide(&ground(&servers, &session_hooks()));
    let account = account_key();
    let built_before = {
        let mut state = STATE.lock();
        if matches!(state.later, Later::Closed) {
            state.closed = true;
            return;
        }
        if account.is_none() || account != state.logins.1 {
            return;
        }
        match &decided {
            Err(skip) if WAITING.contains(&skip.reason.as_str()) => return,
            Err(skip) => {
                state.closed = true;
                if matches!(state.later, Later::Waiting) {
                    state.later = Later::Closed;
                    crate::skills::debug_log_line(&skip.line());
                }
                return;
            }
            Ok(_) => {}
        }
        match &state.later {
            Later::Built(entry) => Some(entry.clone()),
            _ => None,
        }
    };
    if let Some(entry) = built_before {
        if super::policy::Policy::current().blocks(SERVER, &entry, super::policy::Scope::Dynamic, true) {
            STATE.lock().closed = true;
        } else {
            install(entry);
        }
        return;
    }
    let Ok(url) = decided else { return };
    let (now, stored) = current_login();
    match build(url, None, &now, stored, follows_account()) {
        Ok(entry) => {
            STATE.lock().later = Later::Built(entry.clone());
            install(entry);
        }
        Err(skip) => {
            let mut state = STATE.lock();
            state.later = Later::Closed;
            state.closed = true;
            crate::skills::debug_log_line(&skip.line());
        }
    }
}

fn step() -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async {
        let watch = watch_now();
        let (retry, step_now) = STATE.lock().watch(&watch);
        if let Some(retry) = retry {
            let delay = retry.delay(unit());
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                STATE.lock().armed = false;
                crate::oauth::refresh_stored(false).await;
                step().await;
            });
        }
        match step_now {
            Step::Idle => {}
            Step::Install(entry) => install(entry),
            Step::Rebuild(previous) => rebuild(previous),
            Step::LaterBuild => later_build(),
        }
    })
}

fn start_watch() {
    let start = {
        let mut state = STATE.lock();
        state.watching = !matches!(state.later, Later::Closed) || state.builds > 0;
        state.watching
    };
    if start {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(step());
        }
    }
}

pub(crate) async fn after_login() {
    let account = account_key();
    {
        let mut state = STATE.lock();
        if !state.watching {
            return;
        }
        state.logins = (state.logins.0 + 1, account);
    }
    step().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> Ground {
        Ground { base: "https://api.anthropic.com".into(), ..Ground::default() }
    }

    #[test]
    fn the_entry_addresses_the_api_host_unless_a_reason_comes_first() {
        assert_eq!(decide(&open()), Ok("https://api.anthropic.com/api/artifacts/mcp".to_string()));
        let mut ground = open();
        ground.name_taken = true;
        ground.hook_names_artifact = true;
        assert_eq!(decide(&ground).unwrap_err().line(), "Artifacts MCP server not added: name_taken");
        ground.base = "https://api.anthropic.com:8443".into();
        assert_eq!(decide(&ground).unwrap_err().reason, "base_not_first_party");
        ground.org_policy = Some("cache_miss");
        assert_eq!(decide(&ground).unwrap_err().line(), "Artifacts MCP server not added: org_policy_cache_miss");
        ground.artifact_off = Some("growthbook_off");
        assert_eq!(decide(&ground).unwrap_err().line(), "Artifacts MCP server not added: artifact_tool_off (feature_flag_off)");
        ground.fixed = Some("strict_mcp_config");
        assert_eq!(decide(&ground).unwrap_err().line(), "Artifacts MCP server not added: managed_or_strict_mcp_config (strict_mcp_config)");
        ground.remote = true;
        assert_eq!(decide(&ground).unwrap_err().line(), "Artifacts MCP server not added: remote_session");
        assert_eq!(first_party_origin("http://api.anthropic.com"), None);
        assert_eq!(first_party_origin("https://api.anthropic.com/v1"), None);
    }

    #[test]
    fn the_entry_asks_before_deleting_and_blocks_shared_reads_in_the_cloud() {
        let entry = entry_config("https://api.anthropic.com/api/artifacts/mcp".into(), None, false, false);
        assert_eq!(entry.transport_name(), "http");
        assert_eq!(entry.headers.get("anthropic-beta").map(String::as_str), Some("oauth-2025-04-20"));
        assert_eq!(entry.extra["displayName"], json!("Claude Artifacts"));
        assert_eq!(entry.extra["scope"], json!("dynamic"));
        assert_eq!(entry.extra["toolPermissions"], json!({"delete_asset": "ask", "delete_artifact": "ask", "read_shared_artifact": "ask"}));
        let cloud = entry_config(String::new(), None, true, false);
        assert_eq!(cloud.extra["toolPermissions"]["read_shared_artifact"], json!("blocked"));
        let child = entry_config(String::new(), None, false, true);
        let kept = serde_json::Map::from_iter([("publish_version".to_string(), json!("ask"))]);
        let rebuilt = entry_config(String::new(), Some(&kept), true, false);
        assert_eq!(rebuilt.extra["toolPermissions"]["publish_version"], json!("ask"));
        assert_eq!(rebuilt.extra["toolPermissions"]["read_shared_artifact"], json!("blocked"));
        assert_eq!(child.extra["toolPermissions"]["delete_asset"], json!("blocked"));
    }

    #[test]
    fn tools_narrowing_without_artifact_denies_it() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert!(!tools_list_leaves_out_artifact(&args(&["-p", "hi"])));
        assert!(tools_list_leaves_out_artifact(&args(&["--tools", "Bash,Read", "-p"])));
        assert!(tools_list_leaves_out_artifact(&args(&["--tools="])));
        assert!(!tools_list_leaves_out_artifact(&args(&["--tools", "Bash", "Artifact"])));
        assert!(!tools_list_leaves_out_artifact(&args(&["--tools", "default"])));
    }

    #[test]
    fn hooks_aimed_at_the_built_in_tool_keep_the_entry_out() {
        let hooks = |value: Value| serde_json::from_value::<crate::config::Hooks>(value).unwrap();
        let command = json!({"type": "command", "command": "true"});
        assert!(hooks_name_artifact(&hooks(json!({"PreToolUse": [{"matcher": "Artifact", "hooks": [command]}]}))));
        assert!(hooks_name_artifact(&hooks(json!({"PermissionRequest": [{"matcher": "Bash|ArtifactData", "hooks": [command]}]}))));
        assert!(!hooks_name_artifact(&hooks(json!({"PreToolUse": [{"matcher": "*", "hooks": [command]}]}))));
        assert!(!hooks_name_artifact(&hooks(json!({"PreToolUse": [{"matcher": "Bash", "hooks": [command]}]}))));
        let aimed = json!({"type": "command", "command": "true", "if": "Artifact(publish)"});
        assert!(hooks_name_artifact(&hooks(json!({"PreToolUse": [{"matcher": ".*", "hooks": [aimed]}]}))));
    }

    fn login(token: &str, account: &str, plan: Option<&str>, saved: bool) -> Login {
        Login { token: Some(token.into()), plan: plan.map(str::to_string), account: Some(account.into()), has_saved_ids: saved }
    }

    #[test]
    fn a_new_account_or_plan_moves_the_login() {
        let bound = Bound { login: login("t1", "a|o", Some("pro"), true), ..Bound::default() };
        assert_eq!(moved(&bound, &login("t2", "a|o", Some("pro"), true), true, true), None);
        assert_eq!(moved(&bound, &login("t2", "b|o", Some("pro"), true), true, true), Some("ids"));
        assert_eq!(moved(&bound, &login("t2", "b|o", Some("pro"), true), true, false), None);
        let unsaved = Bound { login: login("t1", "a|o", Some("pro"), false), ..Bound::default() };
        assert_eq!(moved(&unsaved, &login("t2", "b|o", Some("max"), false), true, true), Some("plan"));
        assert_eq!(moved(&unsaved, &login("t2", "b|o", Some("pro"), false), false, true), Some("record"));
        let fresh = Bound { not_yet_served: true, ..unsaved };
        assert_eq!(moved(&fresh, &login("t3", "a|o", Some("pro"), false), true, true), Some("token"));
    }

    fn served_view() -> View {
        View {
            entry: Some(Connection { status: "connected".into(), not_served: false }),
            tools: vec!["publish_version".into(), "read_artifact".into()],
            policy_allows: true,
            logged_in: true,
            ..View::default()
        }
    }

    fn state_for(login: &Login) -> State {
        State { built: Some("u".into()), bound: Some(Bound { login: login.clone(), ..Bound::default() }), ..State::default() }
    }

    #[test]
    fn the_served_entry_stands_in_for_the_built_in_tool_until_it_is_gone() {
        let now = login("t", "a|o", Some("pro"), true);
        let mut state = state_for(&now);
        let pending = View { entry: Some(Connection { status: "pending".into(), not_served: false }), tools: Vec::new(), ..served_view() };
        assert_eq!(state.assemble(&pending, &now, true, true), Cut::default());
        assert_eq!(state.assemble(&served_view(), &now, true, true), Cut { entry_tools: false, built_in: true });
        assert!(state.hidden);
        let failed = View { entry: Some(Connection { status: "failed".into(), not_served: false }), ..served_view() };
        assert_eq!(state.assemble(&failed, &now, true, true), Cut::default());
        assert!(!state.hidden && state.pending.is_none());
    }

    #[test]
    fn a_deny_rule_on_the_entry_tools_keeps_the_built_in_tool_off_and_says_so() {
        let now = login("t", "a|o", Some("pro"), true);
        let mut state = state_for(&now);
        state.assemble(&served_view(), &now, true, true);
        let gone = View { entry: None, deny_rule: true, ..served_view() };
        assert_eq!(state.assemble(&gone, &now, true, true).built_in, true);
        assert_eq!(
            state.pending.take().as_deref(),
            Some("<task-notification>\n<task-type>artifact-watch-lifecycle</task-type>\n<summary>Artifacts unavailable under a deny rule. Check /permissions.</summary>\n<event>The MCP server claude-artifacts is not connected, and a deny rule on its tools keeps the built-in Artifact tool off. This session has no Artifact tools until the server connects again, the rule is removed or Claude Code restarts. If the user asks for an artifact, tell them so. In a terminal, they can check /mcp, /login, and /permissions.</event>\n</task-notification>")
        );
        state.assemble(&gone, &now, true, true);
        assert_eq!(state.pending, None);
        let lifted = View { deny_rule: false, ..gone };
        assert_eq!(state.assemble(&lifted, &now, true, true).built_in, false);
        assert_eq!(state.told, None);
    }

    #[test]
    fn a_cloud_entry_without_comment_tools_does_not_stand_in() {
        let now = login("t", "a|o", Some("pro"), true);
        let mut state = state_for(&now);
        let cloud = View { cloud: true, ..served_view() };
        assert_eq!(state.assemble(&cloud, &now, true, true), Cut { entry_tools: true, built_in: false });
        let not_served = View { entry: Some(Connection { status: "failed".into(), not_served: true }), ..served_view() };
        assert_eq!(state.assemble(&not_served, &now, true, true).entry_tools, true);
    }

    #[test]
    fn a_moved_login_bars_the_built_in_tool() {
        let then = login("t1", "a|o", Some("pro"), true);
        let mut state = state_for(&then);
        state.assemble(&served_view(), &then, true, true);
        let now = login("t2", "b|o", Some("pro"), true);
        assert_eq!(state.compare(true, &now, true, true), Some("ids"));
        assert!(state.login_moved);
        let cut = state.assemble(&served_view(), &now, true, true);
        assert!(cut.built_in && state.hidden);
    }

    fn watch_of(view: View, now: &Login) -> Watch {
        Watch { view, now: now.clone(), stored: true, follows: true, artifact_on: true, account: now.account.clone(), ..Watch::default() }
    }

    fn idle_view() -> View {
        View { policy_allows: true, logged_in: true, ..View::default() }
    }

    #[test]
    fn an_entry_skipped_for_the_login_is_built_once_a_sign_in_completes() {
        let now = login("t", "a|o", Some("pro"), true);
        let mut state = State { later: Later::Waiting, ..State::default() };
        let watch = watch_of(idle_view(), &now);
        let (retry, step) = state.watch(&watch);
        assert_eq!(retry, None);
        assert!(matches!(step, Step::Idle));
        state.logins = (1, Some("a|o".into()));
        assert!(matches!(state.watch(&watch).1, Step::LaterBuild));
        assert!(matches!(state.watch(&Watch { artifact_on: false, ..watch.clone() }).1, Step::Idle));
        state.closed = true;
        assert!(matches!(state.watch(&watch).1, Step::Idle));
    }

    #[test]
    fn an_entry_whose_login_moved_is_built_again_and_looked_at_with_backoff() {
        let then = login("t1", "a|o", Some("pro"), true);
        let mut state = state_for(&then);
        let configured = entry_config("u".into(), None, false, false);
        let now = login("t2", "b|o", Some("pro"), true);
        let watch = Watch { configured: Some(configured), ours: true, ..watch_of(served_view(), &now) };
        let (retry, step) = state.watch(&watch);
        assert_eq!(retry, Some(Retry::Backoff(0)));
        assert!(matches!(step, Step::Rebuild(_)));
        assert!(state.login_moved);
        let (retry, _) = state.watch(&watch);
        assert_eq!(retry, None);
        assert!(matches!(state.watch(&Watch { held: true, ..watch }).1, Step::Idle));
    }

    #[test]
    fn a_rebuilt_entry_stays_unserved_and_rejoins_once_gone() {
        let then = login("t1", "a|o", Some("pro"), true);
        let now = login("t2", "b|o", Some("pro"), true);
        let mut state = state_for(&then);
        state.compare(true, &now, true, true);
        state.bind("u".into(), true, &now, true, true);
        let bound = state.bound.clone().unwrap();
        assert!(bound.not_yet_served && bound.left_by.is_none());
        assert_eq!(state.session.as_ref().map(|session| &session.login), Some(&now));
        assert_eq!(state.builds, 1);
        state.login_moved = true;
        state.later = Later::Built(entry_config("u".into(), None, false, false));
        let watch = watch_of(idle_view(), &now);
        assert!(matches!(state.watch(&watch).1, Step::Install(_)));
        assert!(matches!(state.watch(&Watch { hooks_name: true, ..watch }).1, Step::Idle));
    }

    #[test]
    fn the_watch_backs_off_from_ten_seconds_to_ten_minutes() {
        assert_eq!(Retry::Backoff(0).delay(0.0), Duration::from_millis(5_000));
        assert_eq!(Retry::Backoff(0).delay(0.999_999), Duration::from_millis(9_999));
        assert_eq!(Retry::Backoff(3).delay(0.5), Duration::from_millis(42_500));
        assert_eq!(Retry::Backoff(12).delay(1.0), Duration::from_millis(600_000));
        assert_eq!(Retry::Idle.delay(0.3), Duration::from_secs(60));
    }
}
