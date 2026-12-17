use std::sync::{LazyLock, Mutex};

use serde_json::Value;

static TAGGED: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^(?:claude_proj|chan)_(?:staging_|local_)?01[1-9A-HJ-NP-Za-km-z]{22}$").expect("tagged id pattern"));
static UUID: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").expect("uuid pattern"));
const BASE58: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const DIGITS: usize = 22;

const SOURCES: [&str; 7] = ["harness", "user", "project", "local", "flag", "managed", "admin_default"];

#[derive(Clone, Debug, PartialEq)]
pub struct Project {
    pub tagged_id: String,
    pub source: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Resolution {
    pub project: Option<Project>,
    pub written: Option<String>,
    pub ignored: Vec<&'static str>,
    pub server_stated: bool,
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

pub fn tagged_id(written: &str) -> Option<String> {
    let id = js_trim(written);
    if UUID.is_match(id) {
        let mut value = u128::from_str_radix(&id.replace('-', ""), 16).ok()?;
        let mut digits = Vec::new();
        while value > 0 {
            digits.push(BASE58[(value % 58) as usize]);
            value /= 58;
        }
        digits.reverse();
        let digits = String::from_utf8(digits).ok()?;
        return Some(format!("claude_proj_01{digits:1>DIGITS$}"));
    }
    if !TAGGED.is_match(id) {
        return None;
    }
    let mut value: u128 = 0;
    for byte in id[id.len() - DIGITS..].bytes() {
        let digit = BASE58.iter().position(|&b| b == byte)? as u128;
        value = value.checked_mul(58)?.checked_add(digit)?;
    }
    Some(id.to_string())
}

fn short_name(source: &str) -> Option<&'static str> {
    Some(match source {
        "userSettings" => "user",
        "projectSettings" => "project",
        "localSettings" => "local",
        "flagSettings" => "flag",
        "policySettings" => "managed",
        _ => return None,
    })
}

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

fn remote() -> bool {
    crate::config::env_flag("CLAUDE_CODE_REMOTE") == Some(true)
}

fn attribution_allowed() -> bool {
    let base_url = env("ANTHROPIC_BASE_URL").filter(|url| !url.is_empty());
    crate::tips::provider() == "firstParty"
        && base_url.as_deref().is_none_or(super::wire::anthropic_url)
        && env("ANTHROPIC_UNIX_SOCKET").is_none_or(|socket| socket.is_empty())
        && !crate::env_registry::defined_falsy(env("CLAUDE_CODE_ATTRIBUTION_HEADER").as_deref())
}

fn subscriber_attribution() -> bool {
    crate::tools::remote_trigger::claude_ai_subscriber() && attribution_allowed()
}

struct Inputs {
    harness: Option<String>,
    settings: Vec<(String, Value)>,
    project_is_user_file: bool,
    trusted: Box<dyn Fn() -> bool>,
    policy: Option<Value>,
}

fn resolve_local(inputs: &Inputs) -> Resolution {
    let mut ignored = Vec::new();
    if let Some(written) = inputs.harness.as_deref().filter(|written| !js_trim(written).is_empty()) {
        if let Some(id) = tagged_id(written) {
            return Resolution { project: Some(Project { tagged_id: id, source: "harness" }), written: Some(js_trim(written).to_string()), ignored, server_stated: false };
        }
        ignored.push("harness");
    }
    let mut trusted = None;
    let chosen = inputs.settings.iter().rev().find(|(source, _)| {
        if source == "projectSettings" && inputs.project_is_user_file {
            return false;
        }
        !matches!(source.as_str(), "projectSettings" | "localSettings") || *trusted.get_or_insert_with(|| (inputs.trusted)())
    });
    if let Some((source, value)) = chosen {
        if let Some(short) = short_name(source) {
            if let Some(written) = value.as_str().filter(|written| !js_trim(written).is_empty()) {
                if let Some(id) = tagged_id(written) {
                    return Resolution { project: Some(Project { tagged_id: id, source: short }), written: Some(js_trim(written).to_string()), ignored, server_stated: false };
                }
            }
            ignored.push(short);
        }
    }
    let default = inputs.policy.as_ref().and_then(|policy| policy.as_object()).and_then(|policy| policy.get("default"));
    if let Some(written) = default.and_then(Value::as_str).filter(|written| !js_trim(written).is_empty()) {
        if let Some(id) = tagged_id(written) {
            return Resolution { project: Some(Project { tagged_id: id, source: "admin_default" }), written: Some(js_trim(written).to_string()), ignored, server_stated: false };
        }
        ignored.push("admin_default");
    }
    Resolution { project: None, written: None, ignored, server_stated: false }
}

pub fn resolve() -> Option<Resolution> {
    if remote() {
        if !subscriber_attribution() {
            return None;
        }
        let Some(written) = env("CLAUDE_PROJECT_UUID").or_else(|| env("CLAUDE_CODE_SPEND_PROJECT")) else {
            return Some(Resolution::default());
        };
        return Some(match tagged_id(&written) {
            Some(id) => Resolution { project: Some(Project { tagged_id: id.clone(), source: "harness" }), written: Some(id), ignored: Vec::new(), server_stated: true },
            None => Resolution { ignored: vec!["harness"], ..Resolution::default() },
        });
    }
    if !subscriber_attribution() {
        return None;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let project_dir = crate::config::project_config_root().map(std::path::Path::to_path_buf).unwrap_or_else(|| cwd.clone());
    let project_is_user_file = crate::config::setting_source_enabled("userSettings")
        && std::path::absolute(project_dir.join(".claude").join("settings.json")).ok() == std::path::absolute(crate::config::config_dir().join("settings.json")).ok();
    let policy = crate::config::setting_by_source("attributionProjectPolicy").into_iter().find(|(source, _)| source == "policySettings").map(|(_, value)| value);
    let inputs = Inputs {
        harness: env("CLAUDE_CODE_ATTRIBUTION_PROJECT"),
        settings: crate::config::setting_by_source("attributionProject"),
        project_is_user_file,
        trusted: Box::new(move || if crate::transcript::interactive() { crate::config::project_trusted(&cwd) } else { crate::config::persisted_project_trust(&cwd) }),
        policy,
    };
    Some(resolve_local(&inputs))
}

static LAST: Mutex<Option<String>> = Mutex::new(None);

fn current() -> Option<Project> {
    let resolution = resolve();
    let key = match &resolution {
        None => "not sent".to_string(),
        Some(Resolution { project, ignored, .. }) => format!(
            "{}|{}|{}",
            project.as_ref().map_or("undefined", |project| project.tagged_id.as_str()),
            project.as_ref().map_or("undefined", |project| project.source),
            ignored.join(",")
        ),
    };
    let mut last = LAST.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(Resolution { project, ignored, .. }) = &resolution {
        if last.as_deref() != Some(key.as_str()) {
            if !ignored.is_empty() {
                crate::skills::debug_log_at("WARN", &format!("Attribution Project: ignored a value that names no Project (from {})", ignored.join(", ")));
            }
            if let Some(project) = project {
                crate::skills::debug_log_line(&format!("Attribution Project: {} (from {})", project.tagged_id, project.source));
            }
        }
    }
    *last = Some(key);
    resolution.and_then(|resolution| resolution.project)
}

fn header_field(project: Option<Project>) -> Option<String> {
    let project = project?;
    let sent = TAGGED.is_match(&project.tagged_id)
        && SOURCES.contains(&project.source)
        && (project.source == "harness" || !remote())
        && attribution_allowed();
    sent.then(|| format!(" cc_project={}; cc_project_src={};", project.tagged_id, project.source))
}

fn stamp_with(mut body: Vec<u8>, field: &str) -> Vec<u8> {
    const OPEN: &[u8] = b"\"x-anthropic-billing-header: ";
    let Some(start) = super::wire::find(&body, OPEN, 0).map(|at| at + 1) else {
        return body;
    };
    let mut end = start;
    while end < body.len() && body[end] != b'"' {
        end += if body[end] == b'\\' { 2 } else { 1 };
    }
    let end = end.min(body.len());
    let header = &body[start..end];
    let before = [&b" cc_prev_msg="[..], &b" cc_prev_prompt_index="[..]]
        .iter()
        .filter_map(|needle| header.windows(needle.len()).position(|window| window == *needle))
        .min()
        .map_or(end, |at| start + at);
    body.splice(before..before, field.bytes());
    body
}

pub(super) fn stamp(body: Vec<u8>) -> Vec<u8> {
    if super::wire::find(&body, b"x-anthropic-billing-header: ", 0).is_none() {
        return body;
    }
    match header_field(current()) {
        Some(field) => stamp_with(body, &field),
        None => body,
    }
}

fn ignored_origin(source: &str) -> String {
    match source {
        "harness" => "CLAUDE_CODE_ATTRIBUTION_PROJECT".into(),
        "admin_default" => "your organization's default Project".into(),
        "flag" => "attributionProject in --settings".into(),
        other => format!("attributionProject in {}", source_origin(other)),
    }
}

fn tildify(path: &str) -> String {
    let Some(home) = crate::platform::home_dir().map(|home| home.to_string_lossy().into_owned()) else { return path.to_string() };
    if path == home {
        "~".into()
    } else if let Some(rest) = path.strip_prefix(&home).filter(|rest| rest.starts_with(std::path::MAIN_SEPARATOR)) {
        format!("~{rest}")
    } else {
        path.to_string()
    }
}

fn source_origin(source: &str) -> String {
    match source {
        "harness" => "CLAUDE_CODE_ATTRIBUTION_PROJECT".into(),
        "admin_default" => "your organization's default".into(),
        "user" => tildify(&crate::config::config_dir().join("settings.json").to_string_lossy()),
        "project" => ".claude/settings.json".into(),
        "local" => ".claude/settings.local.json".into(),
        "flag" => if crate::config::flag_overlay().contains_key("attributionProject") { "set with /project".into() } else { "--settings".into() },
        "managed" => "managed settings".into(),
        _ => String::new(),
    }
}

fn described(resolution: &Resolution) -> Option<(String, String)> {
    let project = resolution.project.as_ref()?;
    let name = resolution.written.clone().unwrap_or_else(|| project.tagged_id.clone());
    if resolution.server_stated {
        return Some((name, "set by the server for this session".into()));
    }
    let ignored = resolution.ignored.first().map_or(String::new(), |first| format!("; ignored the invalid {}", ignored_origin(first)));
    Some((name, format!("{}{ignored}", source_origin(project.source))))
}

pub fn status_value() -> Option<String> {
    #[cfg(test)]
    if let Some(resolution) = STATUS_RESOLUTION.with(|slot| slot.borrow().clone()) {
        return resolution.as_ref().and_then(described).map(|(name, origin)| format!("{name} ({origin})"));
    }
    let (name, origin) = described(&resolve()?)?;
    Some(format!("{name} ({origin})"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub warning: bool,
    pub high: bool,
}

fn notice_for(resolution: &Resolution, remote: bool) -> Option<Notice> {
    if let Some((name, origin)) = described(resolution) {
        return Some(Notice { text: format!("This session names claude.ai Project {name} for usage reports ({origin})"), warning: false, high: false });
    }
    let first = *resolution.ignored.first()?;
    Some(match first {
        "managed" | "admin_default" => Notice {
            text: format!("No claude.ai Project for usage reports: {} is not a valid Project ID; ask your administrator", ignored_origin(first)),
            warning: true,
            high: false,
        },
        _ => Notice {
            text: if remote {
                "No claude.ai Project for usage reports: the cloud session service sent an invalid Project ID".into()
            } else {
                format!("No claude.ai Project for usage reports: {} is not a Project UUID or claude_proj_ ID", ignored_origin(first))
            },
            warning: true,
            high: true,
        },
    })
}

pub fn startup_notice() -> Option<Notice> {
    notice_for(&resolve()?, crate::runtime_env::var_os("CLAUDE_CODE_REMOTE").is_some_and(|value| !value.is_empty()))
}

#[cfg(test)]
thread_local! {
    pub(crate) static STATUS_RESOLUTION: std::cell::RefCell<Option<Option<Resolution>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn inputs(harness: Option<&str>, settings: Vec<(&str, Value)>, trusted: bool, policy: Option<Value>) -> Inputs {
        Inputs {
            harness: harness.map(str::to_string),
            settings: settings.into_iter().map(|(source, value)| (source.to_string(), value)).collect(),
            project_is_user_file: false,
            trusted: Box::new(move || trusted),
            policy,
        }
    }

    #[test]
    fn a_project_uuid_becomes_its_tagged_id_and_anything_else_names_no_project() {
        assert_eq!(tagged_id(" 123e4567-e89b-12d3-a456-426614174000 ").as_deref(), Some("claude_proj_013FfGK34vwMvVFDedyb2nkf"));
        assert_eq!(tagged_id("00000000-0000-0000-0000-000000000000").as_deref(), Some("claude_proj_011111111111111111111111"));
        assert_eq!(tagged_id("FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF").as_deref(), Some("claude_proj_01YcVfxkQb6JRzqk5kF2tNLv"));
        assert_eq!(tagged_id("claude_proj_01YcVfxkQb6JRzqk5kF2tNLv").as_deref(), Some("claude_proj_01YcVfxkQb6JRzqk5kF2tNLv"));
        assert_eq!(tagged_id("chan_staging_01YcVfxkQb6JRzqk5kF2tNLv").as_deref(), Some("chan_staging_01YcVfxkQb6JRzqk5kF2tNLv"));
        assert_eq!(tagged_id("claude_proj_01YcVfxkQb6JRzqk5kF2tNLw"), None);
        assert_eq!(tagged_id("claude_proj_01zzzzzzzzzzzzzzzzzzzzzz"), None);
        assert_eq!(tagged_id("my project"), None);
        assert_eq!(tagged_id("claude_proj_0lYcVfxkQb6JRzqk5kF2tNLv"), None);
    }

    #[test]
    fn the_highest_trusted_source_decides_and_the_managed_default_comes_last() {
        let id = "claude_proj_01YcVfxkQb6JRzqk5kF2tNLv";
        let uuid = "123e4567-e89b-12d3-a456-426614174000";
        let both = || vec![("userSettings", json!(uuid)), ("localSettings", json!(id))];
        let local = resolve_local(&inputs(None, both(), true, None));
        assert_eq!(local.project, Some(Project { tagged_id: id.into(), source: "local" }));
        let user = resolve_local(&inputs(None, both(), false, None));
        assert_eq!(user.project, Some(Project { tagged_id: "claude_proj_013FfGK34vwMvVFDedyb2nkf".into(), source: "user" }));
        assert_eq!(user.written.as_deref(), Some(uuid));
        let bad = resolve_local(&inputs(Some("nope"), vec![("userSettings", json!(id)), ("flagSettings", json!(7))], true, Some(json!({"default": uuid}))));
        assert_eq!(bad.ignored, ["harness", "flag"]);
        assert_eq!(bad.project.map(|project| project.source), Some("admin_default"));
        let harness = resolve_local(&inputs(Some(id), both(), true, None));
        assert_eq!(harness.project.map(|project| project.source), Some("harness"));
        let mut home = inputs(None, vec![("projectSettings", json!(id))], true, None);
        home.project_is_user_file = true;
        assert_eq!(resolve_local(&home), Resolution::default());
        let none = resolve_local(&inputs(None, Vec::new(), true, Some(json!({"default": "x"}))));
        assert_eq!((none.project, none.ignored), (None, vec!["admin_default"]));
    }

    #[test]
    fn the_project_goes_in_the_billing_header_ahead_of_the_previous_answer() {
        let body = br#"{"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.337.abc; cc_entrypoint=cli; cch=00000; cc_prompt_index=1; cc_turn_index=1; cc_prev_msg=msg_01A;"}],"messages":[]}"#.to_vec();
        let field = " cc_project=claude_proj_01YcVfxkQb6JRzqk5kF2tNLv; cc_project_src=user;";
        assert_eq!(
            String::from_utf8(stamp_with(body, field)).unwrap(),
            r#"{"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.337.abc; cc_entrypoint=cli; cch=00000; cc_prompt_index=1; cc_turn_index=1; cc_project=claude_proj_01YcVfxkQb6JRzqk5kF2tNLv; cc_project_src=user; cc_prev_msg=msg_01A;"}],"messages":[]}"#
        );
        let plain = br#"{"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=v; cc_entrypoint=cli;"}]}"#.to_vec();
        assert_eq!(String::from_utf8(stamp_with(plain, " cc_project=p; cc_project_src=flag;")).unwrap(), r#"{"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=v; cc_entrypoint=cli; cc_project=p; cc_project_src=flag;"}]}"#);
    }

    #[test]
    fn status_names_the_value_as_written_and_what_was_ignored() {
        let resolution = Resolution {
            project: Some(Project { tagged_id: "claude_proj_013FfGK34vwMvVFDedyb2nkf".into(), source: "managed" }),
            written: Some("123e4567-e89b-12d3-a456-426614174000".into()),
            ignored: vec!["harness"],
            server_stated: false,
        };
        assert_eq!(
            described(&resolution),
            Some(("123e4567-e89b-12d3-a456-426614174000".into(), "managed settings; ignored the invalid CLAUDE_CODE_ATTRIBUTION_PROJECT".into()))
        );
        let server = Resolution { server_stated: true, ignored: Vec::new(), ..resolution };
        assert_eq!(described(&server).map(|(_, origin)| origin).as_deref(), Some("set by the server for this session"));
        assert_eq!(described(&Resolution { ignored: vec!["user"], ..Resolution::default() }), None);
        assert_eq!(ignored_origin("project"), "attributionProject in .claude/settings.json");
    }

    #[test]
    fn the_startup_notice_names_the_project_or_warns_about_the_invalid_value() {
        let named = Resolution {
            project: Some(Project { tagged_id: "claude_proj_01YcVfxkQb6JRzqk5kF2tNLv".into(), source: "local" }),
            written: None,
            ignored: vec!["harness"],
            server_stated: false,
        };
        assert_eq!(
            notice_for(&named, false),
            Some(Notice {
                text: "This session names claude.ai Project claude_proj_01YcVfxkQb6JRzqk5kF2tNLv for usage reports (.claude/settings.local.json; ignored the invalid CLAUDE_CODE_ATTRIBUTION_PROJECT)".into(),
                warning: false,
                high: false,
            })
        );
        assert_eq!(notice_for(&Resolution::default(), false), None);
        let admin = notice_for(&Resolution { ignored: vec!["admin_default"], ..Resolution::default() }, false).unwrap();
        assert_eq!(
            (admin.text.as_str(), admin.warning, admin.high),
            ("No claude.ai Project for usage reports: your organization's default Project is not a valid Project ID; ask your administrator", true, false)
        );
        let flag = notice_for(&Resolution { ignored: vec!["flag", "managed"], ..Resolution::default() }, false).unwrap();
        assert_eq!(
            (flag.text.as_str(), flag.warning, flag.high),
            ("No claude.ai Project for usage reports: attributionProject in --settings is not a Project UUID or claude_proj_ ID", true, true)
        );
        let cloud = notice_for(&Resolution { ignored: vec!["harness"], ..Resolution::default() }, true).unwrap();
        assert_eq!(cloud.text, "No claude.ai Project for usage reports: the cloud session service sent an invalid Project ID");
    }
}
