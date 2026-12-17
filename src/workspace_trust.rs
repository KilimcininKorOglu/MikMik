use std::path::Path;

use serde_json::{json, Map, Value};

use crate::config;

const HELP: &str = include_str!("../assets/subhelp/workspace_trust.txt");
const SKEW_MS: i64 = 42_000;

fn trusted(cwd: &Path) -> bool {
    !crate::argv_fast::ignoring_persisted_trust() && config::explicitly_trusted(cwd)
}

fn sign_in_stale(expires_at: Option<i64>) -> bool {
    expires_at.is_some_and(|at| chrono::Utc::now().timestamp_millis() + 300_000 + SKEW_MS >= at)
}

fn may_renew_sign_in() -> bool {
    if crate::runtime_env::var_os("ANTHROPIC_API_KEY").is_some_and(|key| !key.is_empty()) || crate::runtime_env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_some_and(|key| !key.is_empty()) {
        return true;
    }
    match crate::oauth::load() {
        Some(stored) => {
            let subscription = stored.subscription_type.as_deref().is_some_and(|kind| !kind.is_empty());
            !subscription || sign_in_stale(stored.expires_at)
        }
        None => true,
    }
}

fn sandbox_limits_files(cwd: &Path) -> bool {
    if !cfg!(unix) {
        return false;
    }
    let enables = |file: &Path| -> bool {
        let Ok(text) = std::fs::read_to_string(file) else { return false };
        let read = crate::managed_settings::read_settings_file("settings.json", &text);
        match read.doc {
            None => !read.errors.is_empty(),
            Some(doc) => doc.get("sandbox").and_then(|sandbox| sandbox.get("enabled")) == Some(&Value::Bool(true)),
        }
    };
    if enables(&config::config_dir().join("settings.json")) || enables(&crate::managed_settings::root().join("managed-settings.json")) {
        return true;
    }
    let mut dir = Some(cwd);
    while let Some(current) = dir {
        if ["settings.json", "settings.local.json"].iter().any(|name| enables(&current.join(".claude").join(name))) {
            return true;
        }
        dir = current.parent();
    }
    false
}

fn answer(trust_only: bool, may_renew: bool) -> Value {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut object = Map::new();
    object.insert("trusted".into(), json!(trusted(&cwd)));
    object.insert("directory".into(), json!(cwd.display().to_string()));
    if !trust_only {
        object.insert("sandbox_limits_files".into(), json!(sandbox_limits_files(&cwd)));
    }
    object.insert("may_renew_sign_in".into(), json!(may_renew));
    Value::Object(object)
}

pub fn run(args: &[String], positional_only: bool) -> i32 {
    let seen = match crate::editor_edits::parse_leaf(args, positional_only, HELP, &["--json", "--trust-only"], Some("--json"), true, "workspace-trust") {
        Ok(seen) => seen,
        Err(code) => return code,
    };
    config::init_global_config();
    let trust_only = seen.iter().any(|flag| flag == "--trust-only");
    println!("{}", answer(trust_only, may_renew_sign_in()));
    0
}

pub fn fast_path(args: &[String]) -> Option<i32> {
    if args.join("\0") != "--setting-sources\0user\0workspace-trust\0--json\0--trust-only" {
        return None;
    }
    config::init_global_config();
    if crate::oauth::load().is_some_and(|stored| sign_in_stale(stored.expires_at)) {
        return None;
    }
    println!("{}", answer(true, false));
    Some(0)
}

