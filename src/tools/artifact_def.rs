use std::sync::LazyLock;

use serde_json::{json, Value};

use crate::api::ToolDef;
use crate::env_registry::env_tri;

pub(super) fn rollout(name: &str, fallback: bool) -> bool {
    match crate::config::growthbook_feature(name) {
        None | Some(Value::Null) => fallback,
        Some(Value::Bool(flag)) => flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

fn rollout_true(name: &str, fallback: bool) -> bool {
    match crate::config::growthbook_feature(name) {
        None => fallback,
        Some(value) => value == Value::Bool(true),
    }
}

fn remote() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
}

pub(super) fn cloud_session() -> bool {
    remote() && crate::runtime_env::var_os("CLAUDE_CODE_ENVIRONMENT_KIND").is_none()
}

fn entrypoint_env() -> String {
    crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_default()
}

fn cowork_entrypoint() -> bool {
    matches!(entrypoint_env().as_str(), "remote_cowork" | "remote_cowork_trigger")
}

pub(super) fn cowork_host() -> bool {
    cowork_entrypoint()
}

pub(super) fn live_watch() -> bool {
    env_tri("CLAUDE_CODE_ARTIFACT_LIVE_WATCH").unwrap_or_else(|| rollout("tengu_slate_lantern", true))
}

fn watch_rail() -> &'static str {
    if remote() {
        "durable"
    } else if live_watch() {
        "live"
    } else {
        "none"
    }
}

pub(super) fn db_on() -> bool {
    env_tri("CLAUDE_CODE_ARTIFACT_DB").unwrap_or(true)
}

pub(super) fn comments_on() -> bool {
    env_tri("CLAUDE_CODE_ARTIFACT_COMMENTS").unwrap_or_else(|| rollout("tengu_teal_corbel", true))
}

pub(super) fn multi_file_on() -> bool {
    env_tri("CLAUDE_CODE_ARTIFACT_MULTI_FILE").unwrap_or(true)
}

fn type_cloud_create() -> bool {
    env_tri("CLAUDE_CODE_ARTIFACT_TYPE_CLOUD_CREATE").unwrap_or_else(|| rollout("tengu_cobalt_plinth_larch", false))
}

fn path_pin() -> bool {
    env_tri("CLAUDE_CODE_ARTIFACT_PATH_PIN").unwrap_or(true)
}

fn matcher_names_edits(matcher: Option<&str>) -> bool {
    const EDIT_TOOLS: [&str; 2] = ["Edit", "Write"];
    let Some(matcher) = matcher.filter(|m| !m.is_empty() && *m != "*") else {
        return true;
    };
    if matcher.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '|' | ',' | ' ' | '-')) {
        return matcher.split(['|', ',']).map(str::trim).any(|name| EDIT_TOOLS.contains(&name));
    }
    regex::Regex::new(matcher).is_ok_and(|pattern| EDIT_TOOLS.iter().any(|name| pattern.is_match(name)))
}

fn edit_hook_configured() -> bool {
    crate::hooks::event_groups("PreToolUse")
        .iter()
        .any(|group| matcher_names_edits(group.matcher.as_deref()) && !group.hooks.is_empty())
}

fn publish_edits_offered() -> bool {
    env_tri("CLAUDE_CODE_ARTIFACT_PUBLISH_EDITS").unwrap_or(true) && !cowork_entrypoint() && !edit_hook_configured()
}

pub(super) fn assets_on() -> bool {
    if let Some(flag) = env_tri("CLAUDE_CODE_ARTIFACT_ASSETS") {
        return flag;
    }
    if remote() {
        return false;
    }
    super::artifact::roster_capabilities().is_some_and(|capabilities| capabilities.iter().any(|name| name == "assets"))
}

#[derive(Clone, Debug)]
pub(super) struct Gates {
    pub comments: bool,
    pub db: bool,
    pub db_str_replace: bool,
    pub verify: bool,
    pub types: bool,
    pub type_create: bool,
    pub type_catalog: bool,
    pub quickstart: bool,
    pub multi_file: bool,
    pub path_pin_ack: bool,
    pub delete: bool,
    pub open: bool,
    pub capabilities: bool,
    pub hot: bool,
    pub pin: bool,
    pub versions: bool,
    pub watch_rail: &'static str,
    pub publish_edits: bool,
    pub assets: bool,
    pub copy: bool,
}

fn read_gates() -> Gates {
    let comments = comments_on();
    let db = db_on();
    let db_str_replace = db && (env_tri("CLAUDE_CODE_ARTIFACT_DB_STR_REPLACE").unwrap_or_else(|| rollout("tengu_umber_stile", false)));
    let multi_file = multi_file_on();
    let types = multi_file && env_tri("CLAUDE_CODE_ARTIFACT_TYPES").unwrap_or_else(|| rollout("tengu_cobalt_plinth_larch", true));
    let type_create = types && (!remote() || (cloud_session() && type_cloud_create()));
    let type_catalog = types && env_tri("CLAUDE_CODE_ARTIFACT_TYPE_CATALOG").unwrap_or_else(|| rollout("tengu_cobalt_plinth_larch", true));
    let quickstart = type_catalog && type_create && env_tri("CLAUDE_CODE_ARTIFACT_QUICKSTART").unwrap_or(true);
    let verify = !remote() && env_tri("CLAUDE_CODE_ARTIFACT_VERIFY").unwrap_or_else(|| rollout("tengu_osier_pylon_trace", false));
    let delete = !(remote() && !cloud_session())
        && env_tri("CLAUDE_CODE_ARTIFACT_DELETE").unwrap_or_else(|| rollout("tengu_cobalt_plinth_alder", false));
    let open = env_tri("CLAUDE_CODE_ARTIFACT_OPEN_ACTION").unwrap_or_else(|| rollout("tengu_cobalt_plinth_willow", false));
    let pin = !(remote() && !cloud_session()) && env_tri("CLAUDE_CODE_ARTIFACT_PIN").unwrap_or(true);
    let hot = env_tri("CLAUDE_CODE_ARTIFACT_HOT").unwrap_or_else(|| rollout("tengu_copper_hinge_wren", false));
    let path_pin_ack = multi_file && path_pin() && !cowork_entrypoint();
    let assets = assets_on();
    Gates {
        comments,
        db,
        db_str_replace,
        verify,
        types,
        type_create,
        type_catalog,
        quickstart,
        multi_file,
        path_pin_ack,
        delete,
        open,
        capabilities: match crate::env_registry::env_internal("CLAUDE_CODE_ARTIFACT_MCP") {
            crate::env_registry::Parsed::Bool(flag) => flag,
            _ => true,
        },
        hot,
        pin,
        versions: crate::env_registry::env_bool("CLAUDE_CODE_ARTIFACT_VERSIONS"),
        watch_rail: watch_rail(),
        publish_edits: publish_edits_offered(),
        assets,
        copy: assets && rollout("tengu_cobalt_plinth_samphire", false),
    }
}

pub(super) static GATES: LazyLock<Gates> = LazyLock::new(read_gates);

pub(super) fn builder_input(gates: &Gates) -> Value {
    let mut frozen = json!({
        "commentsOn": gates.comments,
        "dbVerbsOn": gates.db,
        "dbStrReplaceOn": gates.db_str_replace,
        "verifyOn": gates.verify,
        "typesOn": gates.types,
        "typeCreateOn": gates.type_create,
        "typeCatalogOn": gates.type_catalog,
        "multiFileOn": gates.multi_file,
        "pathPinAckOn": gates.path_pin_ack,
        "deleteOn": gates.delete,
        "openOn": gates.open,
        "capabilitiesOn": gates.capabilities,
        "hotOn": gates.hot,
        "pinOn": gates.pin,
        "handlersOn": false,
        "shareOn": false,
        "versionsOn": gates.versions,
        "watchRail": gates.watch_rail,
    });
    if gates.quickstart {
        frozen["quickstartOn"] = Value::Bool(true);
    }
    json!({
        "gates": frozen,
        "publishEdits": gates.publish_edits,
        "assetsOn": gates.assets,
        "copyOn": gates.copy,
        "thumbnailOn": rollout_true("tengu_cobalt_plinth_campion", false),
        "republishInlineOn": rollout_true("tengu_cobalt_plinth_thrift", false),
        "coworkHost": cowork_host(),
    })
}

fn evaluate(input: &Value) -> Result<String, String> {
    use boa_engine::{Context, Source};
    let call = format!("artifactToolDefinition({input})");
    // The builder parses on a thread of its own so its depth never meets a
    // small async worker stack.
    std::thread::Builder::new()
        .name("artifact-tool-def".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let mut context = Context::default();
            context.eval(Source::from_bytes(&crate::bundled_assets::ARTIFACT_TOOL_DEF.decode())).map_err(|error| error.to_string())?;
            let value = context.eval(Source::from_bytes(call.as_bytes())).map_err(|error| error.to_string())?;
            value.as_string().map(|text| text.to_std_string_lossy()).ok_or_else(|| "builder returned no text".to_string())
        })
        .map_err(|error| error.to_string())?
        .join()
        .map_err(|_| "builder panicked".to_string())?
}

pub(super) static DEFINITION: LazyLock<ToolDef> = LazyLock::new(|| {
    let text = evaluate(&builder_input(&GATES)).expect("artifact tool builder runs");
    let mut built: serde_json::Map<String, Value> = serde_json::from_str(&text).expect("artifact tool builder returns JSON");
    ToolDef {
        name: super::artifact::NAME.to_string(),
        description: built.remove("description").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default(),
        input_schema: built.remove("input_schema").unwrap_or(Value::Null),
        defer_loading: false,
    }
});

pub(super) fn offers(action: &str) -> bool {
    DEFINITION
        .input_schema
        .pointer("/properties/action/enum")
        .and_then(Value::as_array)
        .is_some_and(|actions| actions.iter().any(|name| name == action))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_gates() -> Gates {
        Gates {
            comments: true,
            db: true,
            db_str_replace: false,
            verify: false,
            types: true,
            type_create: true,
            type_catalog: true,
            quickstart: true,
            multi_file: true,
            path_pin_ack: true,
            delete: false,
            open: false,
            capabilities: true,
            hot: false,
            pin: true,
            versions: false,
            watch_rail: "live",
            publish_edits: true,
            assets: false,
            copy: false,
        }
    }

    fn built(gates: &Gates) -> Value {
        serde_json::from_str(&evaluate(&builder_input(gates)).unwrap()).unwrap()
    }

    #[test]
    fn default_action_set_and_fields() {
        let def = built(&default_gates());
        let actions: Vec<&str> = def["input_schema"]["properties"]["action"]["enum"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(
            actions,
            [
                "publish", "list", "read", "list_types", "describe_type", "quickstart", "comments", "reply", "resolve", "watch", "unwatch",
                "status", "resume_replies", "read_db", "write_db", "list_files", "read_file", "pin", "unpin"
            ]
        );
        let fields: Vec<&String> = def["input_schema"]["properties"].as_object().unwrap().keys().collect();
        assert_eq!(fields.first().map(|s| s.as_str()), Some("action"));
        assert_eq!(fields.last().map(|s| s.as_str()), Some("contract"));
        assert_eq!(fields.len(), 41);
        assert_eq!(def["input_schema"]["properties"]["edits"]["minItems"], 1);
    }

    #[test]
    fn gates_shape_the_schema() {
        let mut gates = default_gates();
        gates.comments = false;
        gates.db = false;
        gates.pin = false;
        gates.assets = true;
        let def = built(&gates);
        let props = def["input_schema"]["properties"].as_object().unwrap();
        for gone in ["thread_id", "acknowledge_duplicate", "db_op", "writes", "pin"] {
            assert!(!props.contains_key(gone), "{gone}");
        }
        for added in ["file_paths", "asset_id", "after"] {
            assert!(props.contains_key(added), "{added}");
        }
        let actions = props["action"]["enum"].as_array().unwrap();
        assert!(actions.iter().any(|a| a == "upload_asset"));
        assert!(!actions.iter().any(|a| a == "comments" || a == "read_db" || a == "pin"));
    }

    #[test]
    fn edit_hook_matchers() {
        assert!(matcher_names_edits(None));
        assert!(matcher_names_edits(Some("*")));
        assert!(matcher_names_edits(Some("Bash|Edit")));
        assert!(matcher_names_edits(Some("Write, Read")));
        assert!(!matcher_names_edits(Some("Bash")));
        assert!(matcher_names_edits(Some("^(Edit|Multi)$")));
        assert!(!matcher_names_edits(Some("^Bash.*$")));
        assert!(!matcher_names_edits(Some("(")));
    }
}
