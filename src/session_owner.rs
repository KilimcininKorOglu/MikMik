use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Map, Value};

const KNOWN_MARKS: &[&str] = &["ldr"];

const STAND_INS: [&str; 3] = ["ANTHROPIC_PROFILE", "CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_FEDERATION_RULE_ID"];

const API_CREDENTIALS: [&str; 3] = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "apiKeyHelper"];

const NAME_WIDTH: usize = 80;

const CURRENT_ACCOUNT: &str = "your current account";

pub(crate) const NOT_OPENED: &str = "This session wasn't opened. Nothing of it was sent, and it is still on this computer.";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Owner(Map<String, Value>);

impl Owner {
    fn new(account: &str, organization: Option<Value>) -> Owner {
        let mut map = Map::new();
        map.insert("accountUuid".into(), json!(account));
        if let Some(organization) = organization {
            map.insert("organizationUuid".into(), organization);
        }
        Owner(map)
    }

    fn account(&self) -> &str {
        self.0.get("accountUuid").and_then(Value::as_str).unwrap_or("")
    }

    fn org(&self) -> Option<&str> {
        self.0.get("organizationUuid").and_then(Value::as_str)
    }

    fn org_set(&self) -> Option<&str> {
        self.org().filter(|org| !org.is_empty())
    }

    fn org_lower(&self) -> Option<String> {
        self.org().map(str::to_lowercase)
    }

    pub(crate) fn restricted(&self) -> Option<Vec<String>> {
        self.0
            .get("restricted")
            .and_then(Value::as_array)
            .map(|marks| marks.iter().filter_map(|mark| mark.as_str().map(str::to_string)).collect())
    }

    fn restricted_text(&self) -> String {
        self.restricted().map_or_else(|| "undefined".to_string(), |marks| marks.join(","))
    }

    fn via(&self) -> Option<&str> {
        self.0.get("via").and_then(Value::as_str)
    }

    fn stands_in(&self) -> bool {
        STAND_INS.contains(&self.account())
    }

    fn api_credential(&self) -> bool {
        API_CREDENTIALS.contains(&self.account())
    }

    pub(crate) fn row(&self, session_id: &str) -> Value {
        let mut row = Map::new();
        row.insert("type".into(), json!("session-owner"));
        row.extend(self.0.clone());
        row.insert("sessionId".into(), json!(session_id));
        Value::Object(row)
    }

    pub(crate) fn from_fields(row: &Value) -> Option<Owner> {
        let account = row.get("accountUuid").and_then(Value::as_str).filter(|account| !account.is_empty())?;
        let mut map = Map::new();
        map.insert("accountUuid".into(), json!(account));
        if let Some(org) = row.get("organizationUuid").and_then(Value::as_str) {
            map.insert("organizationUuid".into(), json!(org));
        }
        let held: Vec<&Value> = row.get("restricted").and_then(Value::as_array).map(|marks| marks.iter().collect()).unwrap_or_default();
        let marks: Vec<&str> = KNOWN_MARKS.iter().copied().filter(|mark| held.iter().any(|held| held.as_str() == Some(mark))).collect();
        if !marks.is_empty() {
            map.insert("restricted".into(), json!(marks));
        }
        if let Some(via) = row.get("via").and_then(Value::as_str).filter(|via| matches!(*via, "login" | "console")) {
            map.insert("via".into(), json!(via));
        }
        Some(Owner(map))
    }

    fn from_row(row: &Value) -> Option<(Owner, Option<&str>)> {
        if !row.is_object() || row.get("type").and_then(Value::as_str) != Some("session-owner") {
            return None;
        }
        Some((Owner::from_fields(row)?, row.get("sessionId").and_then(Value::as_str)))
    }
}

fn marked(owner: &Owner, beside: Option<&Owner>, marks: &[String]) -> Owner {
    let besides = beside.and_then(Owner::restricted).unwrap_or_default();
    let kept: Vec<&str> =
        KNOWN_MARKS.iter().copied().filter(|mark| marks.iter().any(|m| m == mark) || besides.iter().any(|m| m == mark)).collect();
    let mut map = owner.0.clone();
    map.shift_remove("restricted");
    if !kept.is_empty() {
        map.insert("restricted".into(), json!(kept));
    }
    Owner(map)
}

fn same(a: Option<&Owner>, b: Option<&Owner>) -> bool {
    let (Some(a), Some(b)) = (a, b) else { return false };
    !a.account().is_empty() && a.account() == b.account() && a.org_set() == b.org_set()
}

fn same_lower(a: &Owner, b: Option<&Owner>) -> bool {
    let Some(b) = b else { return false };
    let lower = |owner: &Owner| {
        let mut map = owner.0.clone();
        match owner.org_lower() {
            Some(org) => map.insert("organizationUuid".into(), json!(org)),
            None => map.shift_remove("organizationUuid"),
        };
        Owner(map)
    };
    same(Some(&lower(a)), Some(&lower(b)))
}

fn login_to_console(owner: &Owner, now: Option<&Owner>) -> bool {
    owner.via() == Some("login") && now.and_then(Owner::via) == Some("console")
}

fn org_suffix(owner: &Owner) -> String {
    owner.org().and_then(crate::org_state::uuid).map(|org| format!(" (organization {org})")).unwrap_or_default()
}

fn resume_how(owner: &Owner) -> String {
    if owner.account() == "ANTHROPIC_PROFILE" {
        return "from a shell on that profile, with no API key set. If a plain start picks another sign-in, set ANTHROPIC_PROFILE to that profile's name".into();
    }
    if owner.stands_in() || owner.api_credential() {
        let how = if owner.account() == "apiKeyHelper" { "with" } else { "from a shell with" };
        return format!("{how} {} set as it was", owner.account());
    }
    "logged in to that account, from a shell that sets no profile, API key, token, or other provider".into()
}

fn shown(text: &str) -> String {
    use bun_width::StringWidth;
    let mut cleaned = String::with_capacity(text.len());
    let mut line = String::new();
    let mut column = 0usize;
    for ch in text.chars() {
        let code = ch as u32;
        if matches!(code, 65038 | 65039) {
            continue;
        }
        let control = code != 9 && code != 10 && (code < 32 || (127..=159).contains(&code));
        let bidi = code == 1564 || (8234..=8238).contains(&code) || (8294..=8297).contains(&code);
        match ch {
            '\t' => {
                column += line.as_str().width();
                let pad = 8 - column % 8;
                cleaned.push_str(&" ".repeat(pad));
                column += pad;
                line.clear();
            }
            '\n' => {
                cleaned.push('\n');
                column = 0;
                line.clear();
            }
            _ => {
                let ch = if control || bidi { '\u{fffd}' } else { ch };
                cleaned.push(ch);
                line.push(ch);
            }
        }
    }
    let flat = CR_LF.replace_all(&cleaned, " ");
    crate::scheduled_firing::truncate_width(&flat, NAME_WIDTH)
}

static CR_LF: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[\r\n]+").expect("static pattern"));

fn account_name(email: &str, organization: Option<&str>) -> String {
    match organization.filter(|org| !org.is_empty() && *org != format!("{email}'s Organization")) {
        Some(org) => shown(&format!("{email} ({org})")),
        None => shown(email),
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ProfileSignIn {
    explicit: Option<String>,
    federation: bool,
    record: Option<Value>,
}

impl ProfileSignIn {
    fn text(&self, key: &str) -> Option<&str> {
        self.record.as_ref().and_then(|record| record.get(key)).and_then(Value::as_str)
    }

    fn organization_name(&self) -> Option<&str> {
        self.text("organization_name").filter(|name| !name.is_empty())
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct World {
    login: Option<Owner>,
    profile: Option<Owner>,
    marks: Vec<String>,
    verdict_fetched: bool,
    login_ended: bool,
    gate: bool,
    reattach: bool,
    peppy: bool,
    account: Option<Value>,
    known: Option<Value>,
    profile_usable: bool,
    api_key: bool,
    api_owner: Option<Owner>,
    sign_in: ProfileSignIn,
    dialog: bool,
    profile_dialog: bool,
    implicit_user_oauth: bool,
    claude_ai: bool,
    claude_org: bool,
    kept: bool,
    approved: Option<Value>,
}

impl World {
    fn marks_now(&self) -> bool {
        self.marks.iter().any(|mark| KNOWN_MARKS.contains(&mark.as_str()))
    }

    fn named_marks(&self, owner: Option<&Owner>) -> bool {
        owner.is_some_and(|owner| owner.restricted().is_some()) || self.marks_now()
    }

    fn principal(&self) -> Option<Owner> {
        self.login.as_ref().or(self.profile.as_ref()).map(|owner| marked(owner, None, &self.marks))
    }

    fn expired(&self) -> bool {
        self.login.is_some() && self.login_ended
    }

    fn settled(&self) -> bool {
        self.verdict_fetched && !self.expired()
    }

    fn naming(&self, owner: Option<&Owner>) -> Option<Owner> {
        if self.named_marks(owner) { self.principal() } else { self.login.clone() }
    }

    fn under_mark(&self, owner: &Owner) -> bool {
        marked(owner, Some(owner), &self.marks).restricted().is_some()
    }

    fn holds(&self, owner: Option<&Owner>) -> bool {
        owner.is_some_and(|owner| {
            self.under_mark(owner) && self.gate && (!self.reattach || self.outside(Some(owner), self.principal().as_ref()))
        })
    }

    fn outside(&self, owner: Option<&Owner>, now: Option<&Owner>) -> bool {
        let Some(owner) = owner.filter(|owner| owner.restricted().is_some()) else { return false };
        let Some(now) = now else { return true };
        if login_to_console(owner, Some(now)) || self.expired() {
            return true;
        }
        match owner.org_set() {
            Some(org) => Some(org.to_lowercase()) != now.org_lower(),
            None => owner.account() != now.account() || owner.restricted_text() != now.restricted_text(),
        }
    }

    fn naming_owner(&self, owner: Option<&Owner>) -> Option<Owner> {
        let principal = self.naming(owner)?;
        let unsettled = principal.restricted().is_some() && !self.settled();
        let marks = if unsettled { Vec::new() } else { principal.restricted().unwrap_or_default() };
        let named = marked(&principal, owner, &marks);
        if named.restricted().is_some() {
            return Some(named);
        }
        if !named.stands_in() {
            return if unsettled && named.org_set().is_none() { None } else { Some(named) };
        }
        (named.org_set().is_some() && named.account() != "CLAUDE_CODE_OAUTH_TOKEN" && self.peppy && self.settled()).then_some(named)
    }

    fn with_marks_in_force(&self, owner: Option<Owner>) -> Option<Owner> {
        let owner = owner?;
        if owner.restricted().is_some() || marked(&owner, None, &self.marks).restricted().is_none() {
            return Some(owner);
        }
        let now = self.principal();
        Some(if same_lower(&owner, now.as_ref()) && !login_to_console(&owner, now.as_ref()) && self.settled() {
            marked(&owner, None, &self.marks)
        } else {
            owner
        })
    }

    fn reply_owner(&self, owner: Option<&Owner>) -> Option<Owner> {
        if owner.is_some_and(|owner| owner.restricted().is_some()) || !self.marks_now() {
            return None;
        }
        self.with_marks_in_force(owner.cloned().or_else(|| self.naming_owner(None))).filter(|owner| owner.restricted().is_some())
    }

    fn owner_to_name_now(&self, restored_with_no_owner: bool) -> Option<Owner> {
        if restored_with_no_owner && self.marks_now() && self.principal().is_some_and(|owner| owner.restricted().is_some()) {
            return None;
        }
        self.naming_owner(None)
    }

    fn console_key(&self, owner: &Owner) -> bool {
        owner.via() == Some("console") && !self.holds(Some(owner))
    }

    fn name_of(&self, owner: &Owner) -> Option<String> {
        if owner.api_credential() {
            return Some(format!("API key ({})", owner.account()));
        }
        if self.console_key(owner) {
            return Some("a Console API key".into());
        }
        if owner.stands_in() && self.named_marks(Some(owner)) {
            return Some(if owner.account() == "ANTHROPIC_PROFILE" { "a profile".into() } else { owner.account().to_string() });
        }
        let entry = self.known.as_ref()?.get(owner.account())?;
        let email = entry.get("emailAddress")?.as_str()?;
        let key = owner.org().unwrap_or("");
        let organization = entry.get("organizations").and_then(|orgs| orgs.get(key)).and_then(Value::as_str);
        Some(account_name(email, organization))
    }

    fn sign_in_name(&self, owner_name: Option<&str>) -> String {
        let Some(now) = self.principal() else { return "an API key, another provider, or no sign-in".into() };
        if now.account() == "ANTHROPIC_PROFILE" {
            return self.profile_name();
        }
        if now.stands_in() {
            return if Some(now.account()) == owner_name { format!("{} (this shell's value)", now.account()) } else { now.account().to_string() };
        }
        self.login_name(owner_name)
    }

    fn login_name(&self, owner_name: Option<&str>) -> String {
        let account = self.account.as_ref().and_then(Value::as_object).map(|map| Owner(map.clone()));
        if let Some(login) = &self.login {
            if !same(account.as_ref(), Some(login)) {
                return match self.name_of(login) {
                    Some(name) if Some(name.as_str()) != owner_name => name,
                    _ => CURRENT_ACCOUNT.into(),
                };
            }
        }
        let Some(record) = self.account.as_ref() else { return CURRENT_ACCOUNT.into() };
        let Some(email) = record.get("emailAddress").and_then(Value::as_str) else { return CURRENT_ACCOUNT.into() };
        let name = account_name(email, record.get("organizationName").and_then(Value::as_str));
        if Some(name.as_str()) == owner_name { format!("{} (another organization)", account_name(email, None)) } else { name }
    }

    fn profile_name(&self) -> String {
        let sign_in = &self.sign_in;
        let kind = if sign_in.federation {
            "a workload identity"
        } else if sign_in.text("created_by") == Some("claude-code") {
            "a Console sign-in"
        } else if sign_in.record.is_some() {
            "an ant auth login profile"
        } else {
            "a profile"
        };
        let profile = sign_in.explicit.as_deref().map(|name| format!("profile {name}, ")).unwrap_or_default();
        let organization = sign_in.organization_name().map(|name| format!(" ({name})")).unwrap_or_default();
        shown(&format!("{profile}{kind}{organization}"))
    }

    fn profile_names_org(&self, org: Option<&str>) -> bool {
        let profile_org = self.sign_in.text("organization_uuid");
        self.sign_in.organization_name().is_some()
            && profile_org.is_some_and(|profile_org| org.is_some_and(|org| profile_org.eq_ignore_ascii_case(org)))
    }

    pub(crate) fn refusal(&self, owner: Option<&Owner>, lead: &str) -> Option<String> {
        let owner = owner.filter(|owner| owner.restricted().is_some() && self.holds(Some(owner)))?;
        let now = self.principal();
        if !self.outside(Some(owner), now.as_ref()) {
            return None;
        }
        let name = self.name_of(owner);
        let expired = self.expired();
        let console = login_to_console(owner, now.as_ref());
        let same_account = now.as_ref().is_some_and(|now| now.account() == owner.account());
        let who = name.clone().unwrap_or_else(|| if (expired || console) && same_account { "your account" } else { "another account" }.into());
        let belongs = format!("{who}{}", if name.is_none() || owner.stands_in() { org_suffix(owner) } else { String::new() });
        let sign_in = if expired {
            "an expired login".to_string()
        } else if console {
            "a Console API key, whose organization isn't known".to_string()
        } else if let Some(now) = &now {
            let unknown = now.stands_in() && !(now.account() == "ANTHROPIC_PROFILE" && self.profile_names_org(now.org()));
            let suffix = if unknown {
                let named = org_suffix(now);
                if named.is_empty() { ", whose organization isn't known".to_string() } else { named }
            } else {
                String::new()
            };
            format!("{}{suffix}", self.sign_in_name(name.as_deref()))
        } else if self.profile_usable && self.api_key {
            "an API key, which goes out ahead of the profile".to_string()
        } else {
            self.sign_in_name(name.as_deref())
        };
        let login_first = if (expired || console) && !owner.stands_in() { "run claude auth login, then " } else { "" };
        let status = if console { "" } else { " To see your organization, run /status in a new session." };
        Some(format!(
            "{lead} It belongs to {belongs}. Its organization keeps conversations for a limited time, and another sign-in may keep the history longer, so it opens only on a sign-in to that organization. This sign-in is {sign_in}. To continue it, {login_first}resume it {}.{status}",
            resume_how(owner)
        ))
    }
}

fn env_set(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty())
}

fn api_key_helper() -> bool {
    crate::config::merged_setting("apiKeyHelper").is_some_and(|value| value.as_str().is_some_and(|text| !text.is_empty()))
}

fn stored_login_used() -> bool {
    !env_set("CLAUDE_CODE_OAUTH_TOKEN") && !env_set("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
}

fn login_principal(helper: bool) -> Option<Owner> {
    if !crate::desktop_launch::claude_ai_auth_possible(helper) || !stored_login_used() {
        return None;
    }
    let credentials = crate::oauth::read_credentials();
    let tokens = credentials
        .get("claudeAiOauth")
        .filter(|record| record.get("accessToken").and_then(Value::as_str).is_some_and(|token| !token.is_empty()));
    let account = crate::config::global_oauth_account();
    let text = |record: Option<&Value>, key: &str| record.and_then(|record| record.get(key)).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string);
    let other_account = matches!((text(tokens, "accountUuid"), text(account.as_ref(), "accountUuid")), (Some(a), Some(b)) if a != b);
    let source = if text(tokens, "organizationUuid").is_some() || other_account { tokens } else { account.as_ref() };
    let account_uuid = text(source, "accountUuid")?;
    let mut owner = Owner::new(&account_uuid, source.and_then(|record| record.get("organizationUuid")).cloned());
    let claude_ai = crate::oauth::claude_ai_inference_session();
    if claude_ai && text(tokens, "organizationUuid").is_some() {
        owner.0.insert("via".into(), json!("login"));
    }
    if !claude_ai && crate::oauth::api_key_source(helper) == "/login managed key" {
        owner.0.insert("via".into(), json!("console"));
    }
    Some(owner)
}

fn profile_record() -> Option<Value> {
    let precedence = crate::wif::precedence()?;
    if precedence == crate::wif::Precedence::EnvQuad {
        return None;
    }
    let dir = crate::oauth::anthropic_config_dir()?;
    let name = crate::runtime_env::var("ANTHROPIC_PROFILE")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| crate::oauth::active_profile(&dir));
    let config: Option<Value> = std::fs::read_to_string(dir.join("configs").join(format!("{name}.json"))).ok().and_then(|text| serde_json::from_str(&text).ok());
    let path = config
        .as_ref()
        .and_then(|config| config.pointer("/authentication/credentials_path"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("credentials").join(format!("{name}.json")));
    serde_json::from_str(std::fs::read_to_string(path).ok()?.trim()).ok()
}

fn profile_sign_in() -> ProfileSignIn {
    let precedence = crate::wif::precedence();
    let explicit = (precedence == Some(crate::wif::Precedence::ProfileExplicit))
        .then(|| crate::runtime_env::var("ANTHROPIC_PROFILE").ok().map(|name| name.trim().to_string()))
        .flatten();
    let federation = match precedence {
        Some(crate::wif::Precedence::EnvQuad) => true,
        Some(_) => crate::oauth::anthropic_config_dir().is_some_and(|dir| {
            let name = explicit.clone().unwrap_or_else(|| crate::oauth::active_profile(&dir));
            std::fs::read_to_string(dir.join("configs").join(format!("{name}.json")))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|config| config.pointer("/authentication/type").and_then(Value::as_str) == Some("oidc_federation"))
        }),
        None => false,
    };
    ProfileSignIn { explicit, federation, record: profile_record() }
}

fn profile_principal(helper: bool, profile_usable: bool, api_key: bool, record: Option<&Value>) -> Option<Owner> {
    if crate::tips::provider() != "firstParty" {
        return None;
    }
    let profile_pin = profile_usable
        && !api_key
        && matches!(crate::wif::precedence(), Some(crate::wif::Precedence::ProfileExplicit | crate::wif::Precedence::ProfileImplicit));
    let kind = if profile_pin {
        "profile"
    } else if env_set("ANTHROPIC_AUTH_TOKEN") {
        "env-token"
    } else if crate::oauth::api_key_source(helper) == "apiKeyHelper" {
        "none"
    } else if crate::oauth::api_key_source(helper) == "ANTHROPIC_API_KEY" {
        "env-key"
    } else if env_set("CLAUDE_CODE_OAUTH_TOKEN") {
        "env-oauth"
    } else if crate::wif::precedence() == Some(crate::wif::Precedence::EnvQuad) && profile_usable && !api_key {
        "env-federation"
    } else {
        "none"
    };
    let account = match kind {
        "profile" => "ANTHROPIC_PROFILE",
        "env-oauth" => "CLAUDE_CODE_OAUTH_TOKEN",
        "env-federation" => "ANTHROPIC_FEDERATION_RULE_ID",
        "none" if profile_usable => "ANTHROPIC_PROFILE",
        _ => return None,
    };
    let blocked = if account == "CLAUDE_CODE_OAUTH_TOKEN" { !crate::oauth::claude_ai_inference_session() } else { api_key };
    if blocked {
        return None;
    }
    let organization = match kind {
        "env-oauth" => crate::runtime_env::var("CLAUDE_CODE_ORGANIZATION_UUID").ok(),
        "env-federation" => crate::runtime_env::var("ANTHROPIC_ORGANIZATION_ID").ok(),
        _ => record.and_then(|record| record.get("organization_uuid")).and_then(Value::as_str).map(str::to_string),
    };
    Some(Owner::new(account, organization.map(|org| json!(org.to_lowercase()))))
}

fn stored_login_ended() -> bool {
    if env_set("CLAUDE_CODE_OAUTH_TOKEN") || crate::oauth::load().is_some() {
        return false;
    }
    let credentials = crate::oauth::read_credentials();
    let record = credentials.get("claudeAiOauth");
    record.and_then(|record| record.get("refreshToken")).and_then(Value::as_str) == Some("")
        && record
            .and_then(|record| record.get("scopes"))
            .and_then(Value::as_array)
            .is_some_and(|scopes| scopes.iter().any(|scope| scope.as_str() == Some("user:inference")))
}

fn gate_on() -> bool {
    let cloud = crate::config::env_flag("CLAUDE_CODE_REMOTE") == Some(true)
        && crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").is_ok_and(|kind| kind == "anthropic_cloud");
    !cloud && crate::flags::on("tengu_mellow_petal")
}

fn marks_in_force() -> Vec<String> {
    KNOWN_MARKS.iter().filter(|mark| crate::policy_limits::currently_tainted(mark)).map(|mark| mark.to_string()).collect()
}

fn api_principal(helper: bool) -> Option<Owner> {
    if crate::desktop_launch::claude_ai_auth_possible(helper) {
        return None;
    }
    let account = if env_set("ANTHROPIC_AUTH_TOKEN") { "ANTHROPIC_AUTH_TOKEN" } else { crate::oauth::api_key_source(helper) };
    let hosted = env_set("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") || env_set("CLAUDE_CODE_HOST_AUTH_ENV_VAR") || env_set("ANTHROPIC_UNIX_SOCKET");
    (API_CREDENTIALS.contains(&account) && crate::tips::provider() == "firstParty" && !hosted).then(|| Owner::new(account, None))
}

impl World {
    pub(crate) fn now() -> World {
        let helper = api_key_helper();
        let profile_usable = crate::wif::active(helper).is_some();
        let api_key = crate::oauth::api_key_source(helper) != "none";
        let sign_in = profile_sign_in();
        let profile = profile_principal(helper, profile_usable, api_key, sign_in.record.as_ref());
        let root = crate::config::read_global_root();
        let claude_ai = crate::desktop_launch::claude_ai_auth_possible(helper);
        let account = claude_ai.then(crate::config::global_oauth_account).flatten();
        let served = |key: &str| crate::config::growthbook_feature(key).is_some_and(|value| match value {
            Value::Bool(flag) => flag,
            Value::Null => false,
            Value::String(text) => !text.is_empty(),
            Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
            _ => true,
        });
        World {
            login: login_principal(helper),
            profile,
            marks: marks_in_force(),
            verdict_fetched: crate::policy_limits::served_verdict() && crate::policy_limits::last_outcome().is_none_or(|outcome| outcome.success),
            login_ended: stored_login_ended(),
            gate: gate_on(),
            reattach: crate::runtime_env::var_os("CLAUDE_BRIDGE_REATTACH_SESSION").is_some(),
            peppy: served("tengu_peppy_giraffe"),
            claude_org: crate::config::global_oauth_account()
                .and_then(|record| record.get("organizationType").and_then(Value::as_str).map(|kind| kind.starts_with("claude_")))
                .unwrap_or(false),
            account,
            known: root.get("knownAccounts").cloned(),
            profile_usable,
            api_key,
            api_owner: api_principal(helper),
            sign_in,
            dialog: ask::dialog_on(),
            profile_dialog: ask::profile_dialog_on(),
            implicit_user_oauth: implicit_user_oauth(),
            claude_ai,
            kept: crate::org_state::residency_restricted(),
            approved: root.get("approvedAccountMoves").cloned(),
        }
    }
}

fn implicit_user_oauth() -> bool {
    if crate::wif::precedence() != Some(crate::wif::Precedence::ProfileImplicit) {
        return false;
    }
    let Some(dir) = crate::oauth::anthropic_config_dir() else { return false };
    let name = crate::oauth::active_profile(&dir);
    std::fs::read_to_string(dir.join("configs").join(format!("{name}.json")))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|config| config.pointer("/authentication/type").and_then(Value::as_str) == Some("user_oauth"))
}

fn remember_account() {
    if !crate::desktop_launch::claude_ai_auth_possible(api_key_helper()) || !stored_login_used() {
        return;
    }
    let Some(account) = crate::config::global_oauth_account() else { return };
    let Some(uuid) = account.get("accountUuid").and_then(Value::as_str).filter(|uuid| !uuid.is_empty()).map(str::to_string) else { return };
    let org = account.get("organizationUuid").and_then(Value::as_str).unwrap_or("").to_string();
    let email = account.get("emailAddress").cloned();
    let remembered = |root: &Value| -> (bool, Value) {
        let entry = root.get("knownAccounts").and_then(|known| known.get(&uuid));
        let name = match account.get("organizationName") {
            Some(name) if !name.is_null() => name.clone(),
            _ => entry.and_then(|entry| entry.pointer(&format!("/organizations/{}", org.replace('~', "~0").replace('/', "~1")))).filter(|name| !name.is_null()).cloned().unwrap_or(Value::Null),
        };
        let held = entry.is_some_and(|entry| {
            entry.get("emailAddress") == email.as_ref() && entry.get("organizations").and_then(|orgs| orgs.get(&org)) == Some(&name)
        });
        (held, name)
    };
    if remembered(&crate::config::read_global_root()).0 {
        return;
    }
    let _ = crate::config::transact_global(|root| {
        let (held, name) = remembered(root);
        if held {
            return Ok(());
        }
        let Some(object) = root.as_object_mut() else { return Ok(()) };
        let known = object.entry("knownAccounts").or_insert_with(|| json!({}));
        if !known.is_object() {
            *known = json!({});
        }
        let mut organizations = known.get(&uuid).and_then(|entry| entry.get("organizations")).and_then(Value::as_object).cloned().unwrap_or_default();
        organizations.insert(org.clone(), name);
        let mut entry = Map::new();
        if let Some(email) = &email {
            entry.insert("emailAddress".into(), email.clone());
        }
        entry.insert("organizations".into(), Value::Object(organizations));
        known[&uuid] = Value::Object(entry);
        Ok(())
    });
}

const WINDOW: usize = 65536;

fn named_owner(text: &str, session_id: &str) -> Option<Owner> {
    text.split('\n').rev().find_map(|line| {
        let row: Value = serde_json::from_str(line).ok()?;
        if row.get("type").and_then(Value::as_str) != Some("session-owner") || row.get("sessionId").and_then(Value::as_str) != Some(session_id) {
            return None;
        }
        let account = row.get("accountUuid").and_then(Value::as_str).filter(|account| !account.is_empty())?;
        let mut fields = json!({"accountUuid": account});
        for key in ["organizationUuid", "via"] {
            if let Some(value) = row.get(key).filter(|value| value.is_string()) {
                fields[key] = value.clone();
            }
        }
        Owner::from_fields(&fields)
    })
}

static OWNER_ROW: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#""type"\s*:\s*"session-owner""#).expect("static pattern"));

fn first_marked(text: &str) -> Option<Owner> {
    if !text.contains("\"restricted\"") {
        return None;
    }
    text.split('\n')
        .filter(|line| line.contains("\"restricted\"") && OWNER_ROW.is_match(line))
        .filter_map(|line| serde_json::from_str::<Value>(line.trim_start_matches('\u{feff}')).ok())
        .filter_map(|row| Owner::from_row(&row).map(|(owner, _)| owner))
        .find(|owner| owner.restricted().is_some())
}

fn merged(marked_owner: Option<Owner>, own: Owner) -> Owner {
    let Some(marked_owner) = marked_owner.filter(|owner| owner.restricted().is_some()) else { return own };
    let same_sign_in = match marked_owner.org_set() {
        Some(org) => own.org_lower() == Some(org.to_lowercase()),
        None => own.org_set().is_none() && marked_owner.account() == own.account(),
    };
    if !same_sign_in {
        return marked_owner;
    }
    let mut map = own.0.clone();
    if !map.contains_key("restricted") {
        if let Some(marks) = marked_owner.0.get("restricted") {
            map.insert("restricted".into(), marks.clone());
        }
    }
    Owner(map)
}

fn read_bytes(path: &Path) -> Option<Vec<u8>> {
    std::fs::read(path).ok()
}

pub(crate) fn listed_owner(path: &Path) -> Option<Owner> {
    let session_id = path.file_stem()?.to_str()?;
    let bytes = read_bytes(path)?;
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(WINDOW)]).into_owned();
    let tail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(WINDOW)..]).into_owned();
    let own = named_owner(&tail, session_id).or_else(|| named_owner(&head, session_id));
    let tail_lines = tail.find('\n').map_or("", |at| &tail[at + 1..]);
    let marked_owner = first_marked(&format!("{head}\n{tail_lines}"));
    match own {
        Some(own) => Some(merged(marked_owner, own)),
        None => marked_owner,
    }
}

pub(crate) fn file_owner(path: &Path, session_id: &str) -> Option<Owner> {
    let bytes = read_bytes(path)?;
    text_owner(&String::from_utf8_lossy(&bytes), session_id)
}

fn text_owner(text: &str, session_id: &str) -> Option<Owner> {
    let rows = text.lines().filter(|line| line.contains("session-owner")).filter_map(|line| serde_json::from_str::<Value>(line).ok());
    transcript_owner(rows, session_id)
}

fn transcript_owner(rows: impl IntoIterator<Item = impl Borrow<Value>>, session_id: &str) -> Option<Owner> {
    let mut first: Option<Owner> = None;
    let mut own: Option<Owner> = None;
    for row in rows {
        let Some((owner, id)) = Owner::from_row(row.borrow()) else { continue };
        if owner.restricted().is_some() && first.is_none() {
            first = Some(owner.clone());
        }
        if id == Some(session_id) {
            own = Some(owner);
        }
    }
    match own {
        Some(own) => Some(merged(first, own)),
        None => first,
    }
}

#[derive(Default)]
struct Held {
    owner: Option<Owner>,
    restored_with_no_owner: bool,
    agent_files: HashSet<PathBuf>,
}

static HELD: LazyLock<Mutex<HashMap<String, Held>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

// The selected transcript can live in a sibling project directory or be
// an explicit fork source. Its owner must travel with the history we read.
fn restore_snapshot(session_id: &str, owner: Option<Owner>) {
    let Some(owner) = owner else { return };
    let mut held = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = held.entry(session_id.to_string()).or_default();
    if entry.owner.is_none() || owner.restricted().is_some() && entry.owner.as_ref().is_some_and(|prior| prior.restricted().is_none()) {
        entry.owner = Some(owner);
        entry.restored_with_no_owner = false;
    }
}

pub(crate) fn restore_rows(session_id: &str, rows: impl IntoIterator<Item = impl Borrow<Value>>) {
    restore_snapshot(session_id, transcript_owner(rows, session_id));
}

pub(crate) fn restore_text(session_id: &str, text: &str) {
    restore_snapshot(session_id, text_owner(text, session_id));
}

fn restored(path: &Path, session_id: &str) -> Held {
    // A resume's shared parse of the same file says when no line names an
    // owner, and whether any names a message.
    if let Some(rows) = crate::session::cached_rows(path).filter(|rows| !rows.names_owner()) {
        return Held { restored_with_no_owner: rows.names_message(), owner: None, agent_files: HashSet::new() };
    }
    let Some(bytes) = read_bytes(path).filter(|bytes| !bytes.is_empty()) else { return Held::default() };
    let text = String::from_utf8_lossy(&bytes);
    let owner = text_owner(&text, session_id);
    let conversation = text.contains("\"type\":\"user\"") || text.contains("\"type\":\"assistant\"");
    Held { restored_with_no_owner: conversation && owner.is_none(), owner, agent_files: HashSet::new() }
}

fn with_held<T>(session_id: &str, path: &Path, body: impl FnOnce(&mut Held) -> T) -> T {
    let mut held = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = held.entry(session_id.to_string()).or_insert_with(|| restored(path, session_id));
    body(entry)
}

fn remember_if_held(world: &World, owner: Option<&Owner>) {
    if world.holds(owner) {
        remember_account();
    }
}

pub(crate) fn metadata_row(session_id: &str, path: &Path) -> Option<Value> {
    let world = World::now();
    let owner = with_held(session_id, path, |held| {
        let named = held.owner.clone().or_else(|| world.owner_to_name_now(held.restored_with_no_owner));
        let marked_owner = world.with_marks_in_force(named.clone());
        held.owner = if held.restored_with_no_owner && marked_owner.as_ref().is_some_and(|owner| owner.restricted().is_some()) {
            named
        } else {
            marked_owner
        };
        held.owner.clone()
    });
    remember_if_held(&world, owner.as_ref());
    owner.map(|owner| owner.row(session_id))
}

pub(crate) fn reply_row(session_id: &str, path: &Path) -> Option<Value> {
    let marks = !marks_in_force().is_empty();
    if !marks && ask::dialog_on() && with_held(session_id, path, |held| held.owner.is_none()) {
        if let Some(api) = api_principal(api_key_helper()) {
            return adopt(session_id, path, Some(api));
        }
    }
    let held_marked = with_held(session_id, path, |held| held.owner.as_ref().is_some_and(|owner| owner.restricted().is_some()));
    if !marks || held_marked {
        with_held(session_id, path, |held| held.restored_with_no_owner = false);
        return None;
    }
    let world = World::now();
    let owner = with_held(session_id, path, |held| {
        let restored_with_no_owner = std::mem::take(&mut held.restored_with_no_owner);
        let current = held.owner.as_ref().filter(|owner| !owner.api_credential());
        match world.reply_owner(current) {
            Some(owner) => {
                held.owner = Some(owner.clone());
                Some(owner)
            }
            None => {
                if restored_with_no_owner && world.marks_now() && held.owner.is_none() {
                    held.owner = world.naming_owner(None);
                }
                None
            }
        }
    });
    remember_if_held(&world, owner.as_ref());
    owner.map(|owner| owner.row(session_id))
}

pub(crate) fn agent_file_row(session_id: &str, agent_file: &Path) -> Option<Value> {
    let mut held = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = held.get_mut(session_id)?;
    let owner = entry.owner.clone().filter(|owner| owner.restricted().is_some())?;
    entry.agent_files.insert(agent_file.to_path_buf()).then(|| owner.row(session_id))
}

pub(crate) fn current(session_id: &str, path: &Path) -> Option<Owner> {
    with_held(session_id, path, |held| held.owner.clone())
}

pub(crate) fn held_owner(session_id: &str) -> Option<Owner> {
    HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(session_id).and_then(|held| held.owner.clone())
}

pub(crate) fn adopt(session_id: &str, path: &Path, owner: Option<Owner>) -> Option<Value> {
    with_held(session_id, path, |held| {
        held.owner = owner.clone();
        held.restored_with_no_owner = false;
    });
    owner.map(|owner| owner.row(session_id))
}

pub(crate) fn refusal(owner: Option<&Owner>, lead: &str) -> Option<String> {
    let owner = owner?;
    if owner.restricted().is_none() {
        return None;
    }
    World::now().refusal(Some(owner), lead)
}

pub(crate) fn marks_now() -> bool {
    !marks_in_force().is_empty()
}

pub(crate) fn gate() -> bool {
    gate_on()
}

pub(crate) mod ask;
pub(crate) mod hold;

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(value: Value) -> Owner {
        Owner(value.as_object().cloned().unwrap())
    }

    const ORG: &str = "1b4f3c2a-0000-4000-8000-00000000000a";
    const OTHER_ORG: &str = "2c5a4d3b-0000-4000-8000-00000000000b";

    fn settled_world(login: Option<Owner>) -> World {
        World { login, marks: vec!["ldr".into()], verdict_fetched: true, gate: true, ..World::default() }
    }

    #[test]
    fn an_owner_row_carries_its_marks_and_how_it_signed_in() {
        let login = owner(json!({"accountUuid": "acc", "organizationUuid": ORG, "via": "login"}));
        let world = settled_world(Some(login.clone()));
        let named = world.naming_owner(None).unwrap();
        assert_eq!(
            named.row("s").to_string(),
            json!({"type": "session-owner", "accountUuid": "acc", "organizationUuid": ORG, "via": "login", "restricted": ["ldr"], "sessionId": "s"}).to_string()
        );
        let unsettled = World { verdict_fetched: false, ..world.clone() };
        assert_eq!(unsettled.naming_owner(None).unwrap().row("s").to_string(), login.row("s").to_string());
        assert_eq!(world.reply_owner(Some(&login)), Some(named.clone()));
        assert_eq!(world.reply_owner(Some(&named)), None, "an owner that carries the mark is not written again");
        let plain = World { marks: Vec::new(), ..world };
        assert_eq!(plain.naming_owner(None), Some(login));
    }

    #[test]
    fn a_row_keeps_only_marks_and_sign_ins_the_client_knows() {
        let row = json!({"type": "session-owner", "accountUuid": "acc", "organizationUuid": ORG, "restricted": ["zzz", "ldr"], "via": "sso", "sessionId": "s"});
        let (read, id) = Owner::from_row(&row).unwrap();
        assert_eq!(id, Some("s"));
        assert_eq!(Value::Object(read.0), json!({"accountUuid": "acc", "organizationUuid": ORG, "restricted": ["ldr"]}));
        assert!(Owner::from_row(&json!({"type": "session-owner", "accountUuid": ""})).is_none());
    }

    #[test]
    fn a_marked_session_is_refused_on_a_sign_in_to_another_organization() {
        let held = owner(json!({"accountUuid": "acc", "organizationUuid": ORG, "via": "login", "restricted": ["ldr"]}));
        let same = settled_world(Some(owner(json!({"accountUuid": "acc", "organizationUuid": ORG, "via": "login"}))));
        assert_eq!(same.refusal(Some(&held), NOT_OPENED), None, "the same organization opens it");
        let other = World {
            known: Some(json!({"acc": {"emailAddress": "a@example.com", "organizations": {ORG: "Acme"}}})),
            account: Some(json!({"accountUuid": "bcc", "emailAddress": "b@example.com", "organizationUuid": OTHER_ORG, "organizationName": "Beta"})),
            ..settled_world(Some(owner(json!({"accountUuid": "bcc", "organizationUuid": OTHER_ORG, "via": "login"}))))
        };
        assert_eq!(
            other.refusal(Some(&held), NOT_OPENED).unwrap(),
            "This session wasn't opened. Nothing of it was sent, and it is still on this computer. It belongs to a@example.com (Acme). Its organization keeps conversations for a limited time, and another sign-in may keep the history longer, so it opens only on a sign-in to that organization. This sign-in is b@example.com (Beta). To continue it, resume it logged in to that account, from a shell that sets no profile, API key, token, or other provider. To see your organization, run /status in a new session."
        );
        let expired = World { login_ended: true, ..settled_world(Some(owner(json!({"accountUuid": "acc", "organizationUuid": ORG})))) };
        assert_eq!(
            expired.refusal(Some(&held), NOT_OPENED).unwrap(),
            format!("This session wasn't opened. Nothing of it was sent, and it is still on this computer. It belongs to your account (organization {ORG}). Its organization keeps conversations for a limited time, and another sign-in may keep the history longer, so it opens only on a sign-in to that organization. This sign-in is an expired login. To continue it, run claude auth login, then resume it logged in to that account, from a shell that sets no profile, API key, token, or other provider. To see your organization, run /status in a new session.")
        );
        let none = World { gate: true, marks: vec!["ldr".into()], ..World::default() };
        assert!(none.refusal(Some(&held), NOT_OPENED).unwrap().contains("This sign-in is an API key, another provider, or no sign-in."));
        assert_eq!(World { gate: false, ..none.clone() }.refusal(Some(&held), NOT_OPENED), None);
        let unmarked = owner(json!({"accountUuid": "acc", "organizationUuid": ORG}));
        assert_eq!(none.refusal(Some(&unmarked), NOT_OPENED), None);
    }

    #[test]
    fn a_transcript_names_its_marked_owner_merged_with_its_own() {
        let dir = std::env::temp_dir().join(format!("session-owner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("11111111-1111-4111-8111-111111111111.jsonl");
        let id = "11111111-1111-4111-8111-111111111111";
        let rows = [
            json!({"type": "session-owner", "accountUuid": "acc", "organizationUuid": ORG.to_uppercase(), "restricted": ["ldr"], "sessionId": "other"}),
            json!({"type": "user", "message": {"role": "user", "content": "hi"}, "sessionId": id}),
            json!({"type": "session-owner", "accountUuid": "acc", "organizationUuid": ORG, "via": "login", "sessionId": id}),
        ];
        std::fs::write(&path, rows.iter().map(|row| format!("{row}\n")).collect::<String>()).unwrap();
        let expected = json!({"accountUuid": "acc", "organizationUuid": ORG, "via": "login", "restricted": ["ldr"]});
        assert_eq!(Value::Object(listed_owner(&path).unwrap().0), expected);
        assert_eq!(Value::Object(file_owner(&path, id).unwrap().0), expected);
        std::fs::remove_dir_all(&dir).unwrap();
        let other = owner(json!({"accountUuid": "acc", "organizationUuid": OTHER_ORG}));
        assert_eq!(merged(Some(owner(json!({"accountUuid": "acc", "organizationUuid": ORG, "restricted": ["ldr"]}))), other).org(), Some(ORG));
    }

    #[test]
    fn names_are_cleaned_and_cut() {
        assert_eq!(account_name("a@example.com", Some("a@example.com's Organization")), "a@example.com");
        assert_eq!(account_name("a\u{202e}b@x.io", Some("Org\r\nName")), "a\u{fffd}b@x.io (Org\u{fffd} Name)");
        assert_eq!(shown(&"x".repeat(100)).chars().count(), 80);
    }
}
