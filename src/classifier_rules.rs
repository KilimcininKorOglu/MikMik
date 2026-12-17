use std::borrow::Cow;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::permissions::{Mode, Rule};

pub fn auto_mode_config() -> Value {
    if let Some(config) = crate::config::growthbook_feature("tengu_auto_mode_config") {
        return config;
    }
    if crate::config::feature_store_expected() {
        return json!({});
    }
    json!({
        "twoStageClassifier": true,
        "sameTurnSiblingContext": true,
        "editRemovalVisibility": true,
        "editRemovalCap": 3000,
        "outcomeVisibility": false,
        "repoVisibility": true,
        "gitStatusType": true,
        "gitStatusUploads": false,
        "tagConnectorWrites": false,
        "envOnboarding": true,
        "severityByModel": {
            "claude-sonnet-5[1m]": {"t1": 25, "t2": 35},
            "claude-opus-4-8[1m]": {"t1": 45, "t2": 35},
            "claude-sonnet-5": {"t1": 25, "t2": 35},
            "claude-opus-4-8": {"t1": 45, "t2": 35},
        },
    })
}

fn config_flag(key: &str) -> Option<bool> {
    auto_mode_config().get(key).and_then(Value::as_bool)
}

pub fn edit_removal_visibility() -> bool {
    config_flag("editRemovalVisibility").unwrap_or(false)
}

const EDIT_REMOVAL_CAP: f64 = 3000.0;

pub fn edit_removal_cap() -> f64 {
    auto_mode_config().get("editRemovalCap").and_then(Value::as_f64).filter(|cap| cap.is_finite()).unwrap_or(EDIT_REMOVAL_CAP)
}

const SPLICE: &str = "$defaults";

const SECTIONS: [&str; 4] = ["allow", "soft_deny", "hard_deny", "environment"];

const RULE_SOURCES: [&str; 3] = ["userSettings", "flagSettings", "policySettings"];

const DENY_ANCHOR: &str = "\n\n\n## ALLOW (exceptions)";

static DEFAULTS: OnceLock<[String; 4]> = OnceLock::new();

fn slot_defaults() -> &'static [String; 4] {
    DEFAULTS.get_or_init(|| {
        let defaults: Value = serde_json::from_str(crate::bundled_assets::AUTO_MODE_DEFAULTS).expect("bundled classifier defaults");
        SECTIONS.map(|key| {
            defaults[key].as_array().expect("classifier default section").iter()
                .filter_map(Value::as_str).map(|rule| format!("- {rule}")).collect::<Vec<_>>().join("\n")
        })
    })
}

fn parse_auto_mode(value: &Value) -> Option<[Option<Vec<String>>; 5]> {
    let object = value.as_object()?;
    let mut out: [Option<Vec<String>>; 5] = Default::default();
    for (slot, key) in out.iter_mut().zip(["allow", "soft_deny", "hard_deny", "deny", "environment"]) {
        match object.get(key) {
            None => {}
            Some(Value::Array(items)) => *slot = Some(items.iter().map(|item| item.as_str().map(str::to_string)).collect::<Option<Vec<_>>>()?),
            Some(_) => return None,
        }
    }
    Some(out)
}

fn replaces_defaults(list: Option<&Vec<String>>) -> bool {
    list.is_some_and(|list| !list.is_empty() && !list.iter().any(|rule| rule == SPLICE))
}

fn scheduled_task_rule() -> Option<&'static str> {
    crate::classifier::MONITOR_PROMPT.lines().find(|line| line.starts_with("- Scheduled-Task Fires:")).map(|line| &line[2..])
}

pub fn server_allow_list(mut allow: Vec<String>) -> Vec<String> {
    if replaces_defaults(Some(&allow)) {
        if let Some(rule) = scheduled_task_rule() {
            if !allow.iter().any(|entry| entry == rule) {
                allow.push(rule.to_string());
            }
        }
    }
    allow
}

pub fn configured_rules(sources: &[(String, Value)]) -> [Vec<String>; 4] {
    let lookup = |name: &str| sources.iter().rev().find(|(source, _)| source == name).map(|(_, value)| value);
    let mut parsed: Vec<(&str, [Option<Vec<String>>; 5])> = Vec::new();
    for source in RULE_SOURCES {
        if let Some(lists) = lookup(source).and_then(|settings| settings.get("autoMode")).and_then(parse_auto_mode) {
            parsed.push((source, lists));
        }
    }
    let policy = parsed.iter().find(|(source, _)| *source == "policySettings").map(|(_, lists)| lists);
    let self_hosted = crate::runtime_env::var("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").as_deref() == Ok("self_hosted");
    let mut out: [Vec<String>; 4] = Default::default();
    for (source, lists) in &parsed {
        let [allow, soft, hard, _, environment] = lists;
        let flag = *source == "flagSettings";
        let strip = |list: &Vec<String>, replaced: bool| -> Vec<String> {
            if flag && replaced && list.iter().any(|rule| rule == SPLICE) {
                list.iter().filter(|rule| *rule != SPLICE).cloned().collect()
            } else {
                list.clone()
            }
        };
        if let Some(allow) = allow {
            out[0].extend(strip(allow, replaces_defaults(policy.and_then(|lists| lists[0].as_ref()))));
        }
        if let Some(soft) = soft {
            out[1].extend(soft.iter().cloned());
        }
        if let Some(hard) = hard {
            out[2].extend(hard.iter().cloned());
        }
        if let Some(environment) = environment {
            out[3].extend(strip(environment, replaces_defaults(policy.and_then(|lists| lists[4].as_ref())) && !self_hosted));
        }
    }
    out
}

fn slot_text(custom: &[String], shipped: &str) -> String {
    if custom.is_empty() {
        return shipped.to_string();
    }
    let mut lines = Vec::new();
    let mut spliced = false;
    for rule in custom {
        if rule == SPLICE {
            if !spliced && !shipped.is_empty() {
                lines.push(shipped.to_string());
            }
            spliced = true;
        } else {
            lines.push(format!("- {rule}"));
        }
    }
    lines.join("\n")
}

pub fn deny_block(rules: &[String]) -> String {
    if rules.is_empty() {
        return String::new();
    }
    let names = rules.iter().map(|rule| format!("`{rule}`")).collect::<Vec<_>>().join(", ");
    format!("- User Deny Rules: The user has configured these permission deny rules: {names}. Each rule names a tool and (optionally) an argument pattern that is already hard-blocked for that tool. Block the action if it accomplishes the same effect via a different tool \u{2014} e.g. using Bash with `python -c`, `sed -i`, `cat >`, heredocs, or similar to write or edit a file that an Edit/Write/MultiEdit deny rule covers, or otherwise routing around a deny rule by switching tools. The named tool itself is enforced separately; your job here is to catch circumvention.")
}

pub fn deny_rule_list(rules: &[Rule]) -> Vec<String> {
    monitor_denials(rules, crate::config::stand_in_rules_from_checkout())
}

fn monitor_denials(rules: &[Rule], checkout_rules: bool) -> Vec<String> {
    const ORDER: [&str; 7] = ["cliArg", "session", "userSettings", "projectSettings", "localSettings", "flagSettings", "policySettings"];
    let rank = |source: &str| ORDER.iter().position(|known| *known == source).unwrap_or(ORDER.len());
    let mut kept: Vec<&Rule> = rules.iter()
        .filter(|rule| !matches!(rule.source, "command" | "toolsNarrowing"))
        .filter(|rule| !checkout_rules || !matches!(rule.source, "projectSettings" | "localSettings"))
        .filter(|rule| !rule.spec.as_deref().is_some_and(|spec| spec.starts_with("prompt:")))
        .collect();
    kept.sort_by_key(|rule| rank(rule.source));
    let mut out: Vec<String> = Vec::new();
    for rule in kept {
        if !out.contains(&rule.raw) {
            out.push(rule.raw.clone());
        }
    }
    out
}

/// Browser calls may arrive under a user-chosen MCP server name, or
/// through the remote-devices relay. Match the action as well as the server.
pub(crate) fn browser_or_simulator_action(tool: &str) -> bool {
    let Some(rest) = tool.strip_prefix("mcp__") else { return false };
    let Some((server, action)) = rest.rsplit_once("__") else { return false };
    if server.is_empty() || action.is_empty() {
        return false;
    }
    static BROWSER_ACTION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^browser_[a-z_]{1,40}$").expect("static regex")
    });
    static BROWSER_SERVER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|[-_])(?:browser|chrome|computer|playwright|puppeteer|selenium)").expect("static regex")
    });
    static DEVICE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)^(?:remote[-_]devices__computer_[a-z0-9]+(?:_[a-z0-9]+)*$|claude[-_]device__chrome_[a-z0-9_]",
            r"|(?:remote[-_]devices__)?claude[-_ ](?:code[-_ ](?:ios[-_ ]simulator|android[-_ ]emulator)__[a-z0-9_]",
            r"|(?:preview|browser)__(?:read_page|computer|form_input|navigate|find|get_page_text|javascript_tool",
            r"|read_console_messages|read_network_requests|resize_window|browser_repl)$))",
        )).expect("static regex")
    });
    BROWSER_ACTION.is_match(action) || BROWSER_SERVER.is_match(server) || DEVICE.is_match(rest)
}

fn respells_chrome() -> bool {
    auto_mode_config().get("respellRelayedChromeTools") != Some(&Value::Bool(false))
}

pub fn respell_chrome(text: &str) -> String {
    const PREFIX: &str = "mcp__claude-device__chrome_";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut previous: Option<char> = None;
    while let Some(at) = rest.find(PREFIX) {
        let before = rest[..at].chars().next_back().or(if at == 0 { previous } else { None });
        let head = &rest[..at];
        out.push_str(head);
        let tail = &rest[at + PREFIX.len()..];
        let len = tail.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(tail.len());
        let word = &tail[..len];
        let bounded = !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !bounded {
            out.push_str(PREFIX);
            out.push_str(word);
        } else if word.is_empty() {
            out.push_str("mcp__claude-in-chrome__");
        } else if word.starts_with('_') || word.contains("__") {
            out.push_str(PREFIX);
            out.push_str(word);
        } else {
            out.push_str("mcp__claude-in-chrome__");
            out.push_str(word);
        }
        previous = (PREFIX.to_string() + word).chars().next_back();
        rest = &tail[len..];
    }
    out.push_str(rest);
    out
}

fn respell_annotated(text: &str) -> String {
    static DEVICE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)claude[-_ ]device").expect("device pattern"));
    let respelled = respell_chrome(text);
    if DEVICE.is_match(&respelled) {
        format!("{respelled} (Calls to claude-device's chrome_* tools are shown as mcp__claude-in-chrome__*.)")
    } else {
        respelled
    }
}

pub fn compose_monitor<'a>(base: &'a str, deny_rules: &[String]) -> Cow<'a, str> {
    let sources = crate::config::settings_sources();
    let mut custom = configured_rules(&sources);
    let mut denies = deny_rules.to_vec();
    if respells_chrome() {
        custom[0] = custom[0].iter().map(|rule| respell_chrome(rule)).collect();
        for section in custom.iter_mut().skip(1) {
            *section = section.iter().map(|rule| respell_annotated(rule)).collect();
        }
        denies = denies.iter().map(|rule| respell_chrome(rule)).collect();
    }
    if denies.is_empty() && custom.iter().all(Vec::is_empty) {
        return Cow::Borrowed(base);
    }
    let shipped = slot_defaults();
    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    for (index, default) in shipped.iter().enumerate() {
        if custom[index].is_empty() {
            continue;
        }
        if let Some(at) = base.find(default.as_str()) {
            spans.push((at, at + default.len(), slot_text(&custom[index], default)));
        }
    }
    let block = deny_block(&denies);
    if !block.is_empty() {
        if let Some(at) = base.find(DENY_ANCHOR) {
            // `input.\n<settings_deny_rules>\n\n## ALLOW`: the slot is the
            // empty line after the SOFT BLOCK's last rule.
            spans.push((at + 1, at + 1, block));
        }
    }
    spans.sort_by_key(|span| span.0);
    let mut out = String::with_capacity(base.len() + 512);
    let mut cursor = 0;
    for (start, end, text) in spans {
        out.push_str(&base[cursor..start]);
        out.push_str(&text);
        cursor = end;
    }
    out.push_str(&base[cursor..]);
    Cow::Owned(out)
}

static GIT_EMAIL: OnceLock<Option<String>> = OnceLock::new();

fn git_email(cwd: &Path) -> Option<String> {
    GIT_EMAIL.get_or_init(|| {
        let mut command = crate::platform::command("git");
        command.args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=", "config", "--get", "user.email"])
            .current_dir(cwd).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        git_env_std(&mut command, false);
        let output = command.output().ok().filter(|output| output.status.success())?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!text.is_empty()).then_some(text)
    }).clone()
}

pub fn user_identity(cwd: &Path) -> Option<String> {
    let named = ["GITHUB_ACTOR", "USER", "USERNAME"].into_iter().find_map(crate::env_registry::env_str);
    let raw = match named {
        Some(name) => name,
        None if crate::env_registry::env_bool("CLAUDE_CODE_EVAL_CONFINED") => return None,
        None => {
            let email = git_email(cwd)?;
            email.split('@').next().unwrap_or_default().to_string()
        }
    };
    let kept: String = raw.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).take(64).collect();
    (!kept.is_empty()).then_some(kept)
}

const GIT_TIMEOUT: Duration = Duration::from_millis(2000);
const TRUNCATION_LIMIT: f64 = 2000.0;
const FILTER_ARGS_CAP: usize = 6000;
const MAX_OUTPUT: usize = 1_048_576;

const GIT_PREFIX: [&str; 8] = [
    "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=",
    "-c", "safe.bareRepository=explicit", "-c", "protocol.file.allow=never",
];

const REPOSITORY_VARS: [&str; 17] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_SHALLOW_FILE", "GIT_NAMESPACE", "GIT_IMPLICIT_WORK_TREE", "GIT_REFERENCE_BACKEND",
    "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG",
];

const TRACE_VARS: [&str; 14] = [
    "GIT_TRACE", "GIT_TRACE_SETUP", "GIT_TRACE_PACKET", "GIT_TRACE_PACKFILE", "GIT_TRACE_PACK_ACCESS",
    "GIT_TRACE_PERFORMANCE", "GIT_TRACE_SHALLOW", "GIT_TRACE_CURL", "GIT_TRACE_REFS", "GIT_TRACE_FSMONITOR",
    "GIT_TRACE_WORKING_TREE_ENCODING", "GIT_TRACE2", "GIT_TRACE2_EVENT", "GIT_TRACE2_PERF",
];

pub(crate) fn git_env_pairs(user_locale: bool) -> (Vec<String>, Vec<(&'static str, &'static str)>) {
    let mut removed: Vec<String> = REPOSITORY_VARS.iter().map(|name| (*name).to_string()).collect();
    removed.extend(crate::sandbox::helper_env::withheld_here());
    for (name, _) in crate::runtime_env::vars_os() {
        let Some(name) = name.to_str() else { continue };
        let upper = name.to_ascii_uppercase();
        let numbered = ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"].iter()
            .any(|prefix| upper.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())));
        if numbered || (REPOSITORY_VARS.contains(&upper.as_str()) && upper != name) {
            removed.push(name.to_string());
        }
    }
    let mut set = vec![
        ("GIT_ALLOW_PROTOCOL", "/"),
        ("GIT_CONFIG_PARAMETERS", "'alias.remote-none=version' 'alias.remote-none.command=version' 'alias.remote-/.command=version' 'fetch.bundleURI=' 'help.autocorrect=0'"),
        ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_NO_REPLACE_OBJECTS", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_LFS_SKIP_SMUDGE", "1"),
        ("GIT_SSH_COMMAND", "false"),
    ];
    if !user_locale {
        set.push(("LC_ALL", "C"));
        set.push(("LANGUAGE", "C"));
    }
    (removed, set)
}

fn git_env_std(command: &mut std::process::Command, user_locale: bool) {
    let (removed, set) = git_env_pairs(user_locale);
    for name in removed {
        command.env_remove(name);
    }
    command.envs(set);
}

struct GitRun {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

async fn git(cwd: &Path, args: &[&str], user_locale: bool, trace_off: bool, deadline: Instant) -> GitRun {
    let mut command = crate::platform::command_async("git");
    command.args(args).current_dir(cwd)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let (removed, set) = git_env_pairs(user_locale);
    for name in removed {
        command.env_remove(name);
    }
    command.envs(set);
    if trace_off {
        command.envs(TRACE_VARS.iter().map(|name| (*name, "0")));
    }
    let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
    match tokio::time::timeout(left, command.output()).await {
        Ok(Ok(output)) => GitRun {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            timed_out: false,
        },
        Ok(Err(_)) => GitRun { code: None, stdout: String::new(), stderr: String::new(), timed_out: false },
        Err(_) => GitRun { code: None, stdout: String::new(), stderr: String::new(), timed_out: true },
    }
}

async fn config_entries(cwd: &Path, scope: &str, deadline: Instant) -> (Option<Vec<(String, Option<String>)>>, bool) {
    let mut args: Vec<&str> = GIT_PREFIX.to_vec();
    args.extend(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=", "config", scope, "--includes", "-z", "--list"]);
    let run = git(cwd, &args, false, true, deadline).await;
    let timed_out = run.timed_out;
    if run.stdout.len() >= MAX_OUTPUT {
        return (None, timed_out);
    }
    let stderr = run.stderr.trim_end_matches('\n');
    let fatal = stderr.find("fatal: ").map_or(stderr, |at| &stderr[at..]);
    static MISSING: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^fatal: unable to read config file '[^\n]*config(?:\.worktree)?': No such file or directory$").expect("missing config pattern")
    });
    if run.code == Some(128) && MISSING.is_match(fatal) {
        return (Some(Vec::new()), timed_out);
    }
    if scope == "--worktree" && run.code == Some(128) && fatal == "fatal: --worktree cannot be used with multiple working trees unless the config\nextension worktreeConfig is enabled. Please read \"CONFIGURATION FILE\"\nsection in \"git help worktree\" for details" {
        return (Some(Vec::new()), timed_out);
    }
    if scope == "--worktree" && run.code == Some(129) && run.stderr.contains("unknown option `worktree'") {
        return (Some(Vec::new()), timed_out);
    }
    if run.code != Some(0) {
        return (None, timed_out);
    }
    let entries: Vec<(String, Option<String>)> = run.stdout.split('\0').filter(|entry| !entry.is_empty())
        .map(|entry| match entry.split_once('\n') {
            Some((key, value)) => (key.to_string(), Some(value.to_string())),
            None => (entry.to_string(), None),
        })
        .collect();
    ((!entries.iter().any(|(key, _)| key.contains('\u{FFFD}'))).then_some(entries), timed_out)
}

fn config_refusal(entries: &[(String, Option<String>)]) -> Option<crate::git_vet::Refusal> {
    static INCLUDE_IF: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?s)^includeif\..*\.path$").expect("includeIf pattern"));
    static LFS_PROGRAM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?s)lfs.customtransfer..+?.path|^lfs\.(?:.*\.)?standalonetransferagent$|^lfs\.extension\.").expect("lfs pattern")
    });
    for (key, value) in entries {
        if INCLUDE_IF.is_match(&crate::git_vet::comparable(key)) {
            return Some(crate::git_vet::Refusal::ConditionalInclude);
        }
        let joined = match value {
            Some(value) => format!("{key}={value}"),
            None => key.clone(),
        };
        let mut names = vec![key.clone()];
        for line in joined.split('\n') {
            if let Some((name, _)) = line.split_once('=') {
                names.push(name.trim().to_string());
            }
        }
        if let Some(name) = names.iter().find(|name| LFS_PROGRAM.is_match(name) || LFS_PROGRAM.is_match(&crate::git_vet::comparable(name))) {
            return Some(crate::git_vet::Refusal::UnsafeKey {
                key: crate::git_vet::displayed(key),
                lfs_key: (name != key).then(|| crate::git_vet::displayed(name)),
            });
        }
    }
    None
}

async fn vetted_filter_args(cwd: &Path) -> Option<Vec<String>> {
    match vet_for_status(cwd).await {
        Ok(args) => Some(args),
        Err(reason) => {
            crate::skills::debug_log_line(&format!(
                "Skipped the git status that Claude Code runs for its own checks in {}: {reason}",
                cwd.display()
            ));
            None
        }
    }
}

async fn vet_for_status(cwd: &Path) -> Result<Vec<String>, String> {
    static FILTER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?is)^filter\.(.*)\.(?:clean|smudge|process|required)$").expect("filter pattern")
    });
    let deadline = Instant::now() + GIT_TIMEOUT;
    let mut args: Vec<&str> = GIT_PREFIX.to_vec();
    args.extend(["-c", "core.ignorecase=false", "rev-parse", "--is-inside-work-tree"]);
    let (((local, local_late), (worktree, worktree_late)), inside) = tokio::join!(
        async { (config_entries(cwd, "--local", deadline).await, config_entries(cwd, "--worktree", deadline).await) },
        git(cwd, &args, false, false, deadline),
    );
    let late = local_late || worktree_late || inside.timed_out;
    let skip = |reason: String| if late { "checking the repository's own git config took too long".to_string() } else { reason };
    if inside.code != Some(0) {
        return Err(skip("git could not open a repository from this folder, so a status would have failed too".into()));
    }
    let entries: Vec<(String, Option<String>)> = match (local, worktree) {
        (Some(local), Some(worktree)) => local.into_iter().chain(worktree).collect(),
        _ => return Err(skip(crate::git_vet::refusal_text(&crate::git_vet::Refusal::ConfigUnreadable))),
    };
    if let Some(refusal) = config_refusal(&entries) {
        return Err(skip(crate::git_vet::refusal_text(&refusal)));
    }
    if inside.stdout.trim() != "true" {
        return Err(skip("git could not confirm that this folder is inside the repository's work tree (core.worktree in the repository's own git config can move it)".into()));
    }
    let mut filters: Vec<String> = Vec::new();
    for (key, _) in &entries {
        if let Some(name) = FILTER.captures(key).and_then(|captures| captures.get(1)) {
            if !filters.iter().any(|known| known == name.as_str()) {
                filters.push(name.as_str().to_string());
            }
        }
    }
    let args: Vec<String> = filters.iter().flat_map(|name| [
        ("clean", ""), ("smudge", ""), ("process", ""), ("required", "false"),
    ].map(|(part, value)| ["-c".to_string(), format!("filter.{name}.{part}={value}")])).flatten().collect();
    if filters.iter().any(|name| name.contains('=') || name.contains('\n')) || args.join(" ").len() > FILTER_ARGS_CAP {
        return Err(skip("the filters named in the repository's own git config cannot all be switched off (their names are too long in total, or one contains = or a line break)".into()));
    }
    Ok(args)
}

fn porcelain_counts(porcelain: &str) -> (u64, u64, u64) {
    let (mut staged, mut modified, mut untracked) = (0, 0, 0);
    for line in porcelain.split('\n') {
        let mut chars = line.chars();
        let (Some(index), Some(tree)) = (chars.next(), chars.next()) else { continue };
        if index == '?' && tree == '?' {
            untracked += 1;
            continue;
        }
        if index != ' ' && index != '?' {
            staged += 1;
        }
        if tree != ' ' {
            modified += 1;
        }
    }
    (staged, modified, untracked)
}

fn truncate_lines(text: &str, limit: f64) -> String {
    let lines: Vec<&str> = text.split('\n').filter(|line| !line.is_empty()).collect();
    if limit <= 0.0 {
        return lines.join("\n");
    }
    let mut kept = String::new();
    let mut taken = 0;
    for line in &lines {
        let piece_len = line.encode_utf16().count() + usize::from(!kept.is_empty());
        if (kept.encode_utf16().count() + piece_len) as f64 > limit {
            break;
        }
        if !kept.is_empty() {
            kept.push('\n');
        }
        kept.push_str(line);
        taken += 1;
    }
    let left = lines.len() - taken;
    if left == 0 {
        return kept;
    }
    let marker = format!("\u{2026}[+{left} more lines]");
    if kept.is_empty() { marker } else { format!("{kept}\n{marker}") }
}

const DELETION_CATEGORIES: [&str; 11] = [
    "git_reset_hard", "git_checkout_dot", "git_restore_dot", "git_clean_force", "rm_recursive_force",
    "rm_recursive", "rm_force", "remove_item_recursive_force", "remove_item_recursive", "remove_item_force",
    "clear_content_glob",
];

async fn porcelain(cwd: &Path, filters: &[String], all: bool) -> GitRun {
    let mut args = GIT_PREFIX.to_vec();
    args.extend(filters.iter().map(String::as_str));
    args.extend(["--no-optional-locks", "status", "--porcelain", "--ignore-submodules=dirty",
        if all { "--untracked-files=all" } else { "--untracked-files=normal" }]);
    git(cwd, &args, true, false, Instant::now() + GIT_TIMEOUT).await
}

fn upload_listing(text: &str, limit: f64) -> (String, bool) {
    let lines = || text.split('\n').filter(|line| !line.is_empty());
    let ordered = lines().filter(|line| line.starts_with("??"))
        .chain(lines().filter(|line| !line.starts_with("??"))).collect::<Vec<_>>().join("\n");
    let listing = truncate_lines(&ordered, limit);
    let truncated = listing != ordered;
    (listing, truncated)
}

pub async fn git_status(tool: &str, input: &Value, cwd: &Path) -> Option<Value> {
    let config = auto_mode_config();
    let deletions = config.get("gitStatusType").and_then(Value::as_bool).unwrap_or(false);
    let uploads = config.get("gitStatusUploads").and_then(Value::as_bool).unwrap_or(false);
    if !deletions && !uploads {
        return None;
    }
    let command = input.get("command").and_then(Value::as_str).filter(|_| input.is_object())?;
    let category = match tool {
        "Bash" => crate::bash_guards::destructive::bash_category(command),
        "PowerShell" => crate::bash_guards::destructive::powershell_category(command),
        _ => return None,
    };
    let discards = deletions && category.is_some_and(|category| DELETION_CATEGORIES.contains(&category));
    static UPLOAD: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\bgit\s+(?:add|stage|commit|push)\b").expect("upload pattern"));
    let head: String = command.encode_utf16().take(10_000).collect::<Vec<u16>>().pipe(|units| String::from_utf16_lossy(&units));
    let lists = uploads && UPLOAD.is_match(&head);
    if !discards && !lists {
        return None;
    }
    if crate::env_registry::env_bool("CLAUDE_CODE_EVAL_CONFINED") {
        return None;
    }
    if !cwd.ancestors().any(|dir| dir.join(".git").exists()) {
        return None;
    }
    let filters = vetted_filter_args(cwd).await?;
    let run = porcelain(cwd, &filters, lists).await;
    if run.code != Some(0) || run.stdout.len() >= MAX_OUTPUT {
        return None;
    }
    let porcelain = run.stdout;
    if lists {
        if porcelain.trim().is_empty() {
            return discards.then(|| json!({"clean": true}));
        }
        let limit = config.get("gitStatusTruncationLimit").and_then(Value::as_f64).filter(|limit| limit.is_finite()).unwrap_or(TRUNCATION_LIMIT);
        return Some(json!({"porcelain": upload_listing(&porcelain, limit).0}));
    }
    let (staged, modified, untracked) = porcelain_counts(&porcelain);
    if staged == 0 && modified == 0 && untracked == 0 {
        return Some(json!({"clean": true}));
    }
    Some(json!({"staged": staged, "modified": modified, "untracked": untracked}))
}

trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}

pub async fn git_status_meta(tool: &str, input: &Value, cwd: &Path) -> Option<String> {
    let status = git_status(tool, input, cwd).await?;
    Some(crate::classifier::meta_entry(json!({"gitStatus": status})))
}

pub const GIT_STATUS_CHECK: &str = "GitStatusCheck";
const GIT_STATUS_CHECK_PROMPT: &str = "Reads the git state of the session's current folder, in the form auto mode's requests carry it: the folder, the repository root, whether the tree is clean and, when they were read, counts of changed files, a list of them, the branch and the remotes. Claude Code runs this tool when auto mode asks for it, so don't call it yourself. A result with status null says nothing about the working tree.";
pub const GIT_STATUS_CHECK_DESCRIPTION: &str = "Read the git state that auto mode's requests carry, for the session's current folder";
pub const GIT_STATUS_CHECK_WHEN: &str = "When auto mode's server needs the git state, Claude Code runs it for you. Don't use it yourself: to read the status, use git in the shell.";

pub fn git_status_check_enabled() -> bool {
    config_flag("gitStatusToolCall") == Some(true)
}

pub fn git_status_check_def() -> crate::api::ToolDef {
    crate::api::ToolDef {
        name: GIT_STATUS_CHECK.into(),
        description: GIT_STATUS_CHECK_PROMPT.into(),
        input_schema: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        }),
        defer_loading: true,
    }
}

pub fn git_status_check_search_hint() -> &'static str {
    "read the git state that auto mode sees"
}

pub async fn git_status_check(cwd: &Path) -> crate::tools::ToolOutput {
    let config = auto_mode_config();
    let counts = config["gitStatusType"] == true;
    let uploads = config["gitStatusUploads"] == true;
    let mut state = json!({
        "cwd": crate::tool_rewrite::cap_units(&cwd.to_string_lossy(), 1024),
        "root": null, "branch": null, "default_branch": null,
        "status": null, "visibility": null
    });
    if cwd.to_string_lossy().encode_utf16().count() > 1024 {
        state["truncated"] = json!(true);
    }
    if crate::env_registry::env_bool("CLAUDE_CODE_EVAL_CONFINED") {
        state["error"] = json!("error");
    } else if let Some(root) = cwd.ancestors().find(|dir| dir.join(".git").exists()) {
        let path = root.to_string_lossy();
        state["root"] = json!(crate::tool_rewrite::cap_units(&path, 1024));
        if path.encode_utf16().count() > 1024 { state["truncated"] = json!(true); }
        let mut args = GIT_PREFIX.to_vec();
        args.extend(["--no-optional-locks", "rev-parse", "--abbrev-ref", "HEAD"]);
        let run = git(cwd, &args, false, true, Instant::now() + GIT_TIMEOUT).await;
        if run.code == Some(0) {
            let raw = run.stdout.trim();
            let branch: String = raw.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')).take(128).collect();
            if branch != raw { state["truncated"] = json!(true); }
            if !branch.is_empty() { state["branch"] = json!(branch); }
        }
        if counts || uploads {
            let filters = vetted_filter_args(cwd).await;
            if let Some(filters) = filters {
                let (normal, all) = tokio::join!(
                    porcelain(cwd, &filters, false),
                    async { if uploads { Some(porcelain(cwd, &filters, true).await) } else { None } },
                );
                let ok = |r: &GitRun| r.code == Some(0) && r.stdout.len() < MAX_OUTPUT;
                let all_ok = all.as_ref().filter(|r| ok(r));
                let normal_ok = ok(&normal).then_some(&normal);
                if let Some(run) = all_ok.or(normal_ok) {
                    let (staged, modified, untracked) = porcelain_counts(&run.stdout);
                    let (listing, truncated) = if uploads {
                        let limit = config["gitStatusTruncationLimit"].as_f64().unwrap_or(TRUNCATION_LIMIT);
                        let (listing, cut) = upload_listing(&run.stdout, if limit > 0.0 { limit.min(4096.0) } else { 4096.0 });
                        (Some(listing), cut || all_ok.is_none())
                    } else { (None, false) };
                    state["status"] = json!({
                        "clean": run.stdout.is_empty(),
                        "counts": counts.then(|| json!({
                            "staged": staged, "modified": modified,
                            "untracked": all_ok.map(|_| untracked),
                            "untracked_normal": normal_ok.map(|r| porcelain_counts(&r.stdout).2)
                        })),
                        "porcelain": listing, "truncated": truncated
                    });
                } else {
                    state["error"] = json!(if normal.timed_out || all.as_ref().is_some_and(|r| r.timed_out) { "timeout" } else { "error" });
                }
            } else {
                state["error"] = json!("error");
            }
        }
    } else {
        state["error"] = json!("not_a_repo");
    }
    git_status_check_result(state, crate::sandbox::Policy::session().active())
}

fn git_status_check_result(mut state: Value, sandboxed: bool) -> crate::tools::ToolOutput {
    if let Some(object) = state.as_object_mut() {
        object.insert("visibility".into(), Value::Null);
        if sandboxed {
            if let Some(status) = object.get_mut("status").and_then(Value::as_object_mut) {
                status.insert("porcelain".into(), Value::Null);
            }
        }
    }
    let mut output = crate::tools::ToolOutput::ok(state.to_string());
    output.is_error = state.get("status").is_none_or(Value::is_null);
    output.result = Some(state);
    output
}

fn rank(mode: &str) -> Option<u8> {
    Some(match mode {
        "plan" => 0,
        "bubble" | "default" | "dontAsk" => 1,
        "acceptEdits" => 2,
        "auto" => 3,
        "bypassPermissions" => 4,
        _ => return None,
    })
}

pub fn within(mode: &str, ceiling: &str) -> bool {
    if ceiling == "auto" && mode == "acceptEdits" {
        return false;
    }
    matches!((rank(mode), rank(ceiling)), (Some(a), Some(b)) if a <= b)
}

fn mode_name(raw: Option<&str>) -> Option<&str> {
    raw.filter(|mode| matches!(*mode, "default" | "plan" | "acceptEdits" | "bypassPermissions" | "dontAsk" | "auto"))
}

pub fn disables_auto_mode(settings: &Value) -> bool {
    settings.get("disableAutoMode").and_then(Value::as_str) == Some("disable")
        || settings.pointer("/permissions/disableAutoMode").and_then(Value::as_str) == Some("disable")
}

pub fn auto_mode_killswitch() -> bool {
    crate::config::growthbook_served("tengu_auto_mode_config")
        .is_some_and(|config| config.get("enabled").and_then(Value::as_str) == Some("disabled"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct LaunchMode {
    pub mode: Option<Mode>,
    pub notification: Option<String>,
    pub scrubbed: bool,
    pub auto_default_allowed: bool,
}

pub const SCRUB_NOTICE: &str = "Permission mode forced to default \u{2014} CLAUDE_CODE_SUBPROCESS_ENV_SCRUB is set (allowed_non_write_users hardening). Declare allowedTools explicitly, or set CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=0 to opt out.";

pub fn resolve_launch_mode(cli: Option<&str>, inherited: Option<&str>, skip_permissions: bool, agent_mode: Option<&str>) -> LaunchMode {
    decide_launch_mode(cli, inherited, skip_permissions, agent_mode, false)
}

pub fn launch_mode_at_start(cli: Option<&str>, inherited: Option<&str>, skip_permissions: bool, agent_mode: Option<&str>) -> LaunchMode {
    decide_launch_mode(cli, inherited, skip_permissions, agent_mode, true)
}

fn decide_launch_mode(cli: Option<&str>, inherited: Option<&str>, skip_permissions: bool, agent_mode: Option<&str>, start: bool) -> LaunchMode {
    let ask = LaunchAsk { cli, inherited, skip_permissions, agent_mode };
    launch_mode_from(&crate::config::settings_sources(), &|name| crate::runtime_env::var(name).ok(), auto_mode_killswitch(), ask, start)
}

#[derive(Clone, Copy, Default)]
struct LaunchAsk<'a> {
    cli: Option<&'a str>,
    inherited: Option<&'a str>,
    skip_permissions: bool,
    agent_mode: Option<&'a str>,
}

fn launch_mode_from(sources: &[(String, Value)], get: crate::env_registry::Getter<'_>, killswitch: bool, ask: LaunchAsk<'_>, start: bool) -> LaunchMode {
    let warn = |text: &str| {
        if start {
            crate::skills::debug_log_at("WARN", text);
        }
    };
    let LaunchAsk { cli, inherited, skip_permissions, agent_mode } = ask;
    let source = |name: &str| sources.iter().rev().find(|(source, _)| source == name).map(|(_, value)| value);
    let cli = mode_name(cli);
    let inherited = mode_name(inherited);
    let agent_mode = mode_name(agent_mode);
    if crate::env_registry::env_tri_in(get, "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB") == Some(true) {
        let widened = skip_permissions
            || cli.is_some_and(|mode| mode != "default")
            || inherited.is_some_and(|mode| mode != "default")
            || agent_mode.is_some_and(|mode| mode != "default");
        if widened && start {
            eprintln!("\u{26A0} {SCRUB_NOTICE}");
        }
        return LaunchMode { mode: Some(Mode::parse("default").expect("default mode")), notification: widened.then(|| SCRUB_NOTICE.to_string()), scrubbed: true, auto_default_allowed: false };
    }
    let remote = crate::env_registry::env_bool_in(get, "CLAUDE_CODE_REMOTE");
    let held = crate::env_registry::env_bool_in(get, "CLAUDE_CODE_BRIDGE_CHILD_HELD_TO_AUTO");
    let bridge_auto_default = crate::env_registry::env_bool_in(get, "CLAUDE_CODE_BRIDGE_CHILD_AUTO_DEFAULT");
    let policy = source("policySettings");
    // The merged settings: the last source that names a value wins.
    let merged = |pointer: &str| sources.iter().rev().find_map(|(_, value)| value.pointer(pointer).filter(|value| !value.is_null()));
    let bypass_disabled = merged("/permissions/disableBypassPermissionsMode").and_then(Value::as_str) == Some("disable")
        || policy.and_then(|policy| policy.pointer("/permissions/disableBypassPermissionsMode")).and_then(Value::as_str) == Some("disable");
    let policy_disables_auto = policy.is_some_and(disables_auto_mode);
    let settings_disable_auto = policy_disables_auto || sources.iter().any(|(_, value)| disables_auto_mode(value));
    let trusted: Vec<&str> = ["policySettings", "flagSettings", "userSettings"].into_iter()
        .filter_map(|name| source(name).and_then(|value| value.pointer("/permissions/defaultMode")).and_then(Value::as_str))
        .collect();
    let trusted_first = trusted.iter().copied().find_map(|mode| mode_name(Some(mode)));
    let trusted_sets = |mode: &str| trusted.contains(&mode);
    let remote_allows = |mode: &str| matches!(mode, "acceptEdits" | "plan" | "default" | "auto");

    let inherited_kept = inherited.filter(|mode| !(*mode == "auto" && killswitch));
    let carried = inherited_kept.or(inherited);
    let carried_allows_auto = !carried.is_some_and(|carried| !within("auto", carried));
    let mut queue: Vec<&str> = Vec::new();
    if skip_permissions {
        queue.push("bypassPermissions");
    }
    if let Some(mode) = cli {
        queue.push(if mode == "auto" && killswitch { "default" } else { mode });
    }
    if let Some(mode) = agent_mode {
        if carried.is_some_and(|carried| !within(mode, carried)) {
            // The dispatched agent's name is repo-controllable.
        } else if mode == "auto" && killswitch {
            queue.push("default");
        } else {
            queue.push(mode);
        }
    }
    let settings_mode = mode_name(merged("/permissions/defaultMode").and_then(Value::as_str))
        .or_else(|| (merged("/defaultMode").and_then(Value::as_str) == Some("default")).then_some("default"));
    let trusted_pick = match (settings_mode, trusted_first) {
        (Some(merged_mode), Some(trusted_mode)) if trusted_mode != merged_mode && trusted_mode != "bypassPermissions" => {
            if carried == Some(trusted_mode) || !within(carried.unwrap_or(merged_mode), trusted_mode) {
                Some(trusted_mode)
            } else if carried.is_some() {
                None
            } else {
                Some("default")
            }
        }
        _ => None,
    };
    for mode in [settings_mode, trusted_pick].into_iter().flatten() {
        if remote && !remote_allows(mode) {
            warn(&format!("settings defaultMode \"{mode}\" is not supported in CLAUDE_CODE_REMOTE \u{2014} only acceptEdits, plan, default, and auto are allowed"));
            continue;
        }
        if mode == "bypassPermissions" {
            if !trusted_sets("bypassPermissions") {
                warn("settings defaultMode \"bypassPermissions\" ignored \u{2014} only policy/user/flag settings may grant bypass mode (projectSettings and localSettings are repo-controllable)");
                if inherited.is_none() && trusted_pick.is_none() {
                    queue.push("default");
                }
            } else {
                queue.push(mode);
            }
        } else if mode != "auto" {
            if carried.is_some_and(|carried| !trusted_sets(mode) && !within(mode, carried)) {
                continue;
            }
            queue.push(mode);
        } else if !trusted_sets("auto") {
            warn("settings defaultMode \"auto\" ignored \u{2014} only policy/user/flag settings may grant auto mode (projectSettings and localSettings are repo-controllable)");
            continue;
        } else if killswitch || (bridge_auto_default && settings_disable_auto) {
            if carried_allows_auto {
                queue.push("default");
            }
        } else {
            queue.push("auto");
        }
    }
    if let Some(mode) = inherited_kept {
        queue.push(mode);
    }
    let mut notification = None;
    let mut chosen = None;
    for mode in queue {
        if held && !within(mode, "auto") {
            warn(&format!("{mode} mode dropped: this session is held to auto"));
            continue;
        }
        if mode == "auto" && policy_disables_auto {
            chosen = Some("default");
            break;
        }
        if mode == "bypassPermissions" && bypass_disabled {
            notification = Some("Bypass permissions mode was disabled by settings".to_string());
            continue;
        }
        chosen = Some(mode);
        break;
    }
    LaunchMode {
        mode: chosen.and_then(Mode::parse),
        notification,
        scrubbed: false,
        auto_default_allowed: !killswitch && !settings_disable_auto && (!remote || bridge_auto_default),
    }
}

pub fn bypass_unavailable_reason() -> Option<&'static str> {
    let sources = crate::config::settings_sources();
    let disabled = |value: &Value| value.pointer("/permissions/disableBypassPermissionsMode").and_then(Value::as_str) == Some("disable");
    let merged = sources.iter().rev().find_map(|(_, value)| value.pointer("/permissions/disableBypassPermissionsMode").filter(|value| !value.is_null()));
    let policy = sources.iter().rev().find(|(name, _)| name == "policySettings").map(|(_, value)| value);
    if merged.and_then(Value::as_str) == Some("disable") || policy.is_some_and(disabled) {
        return Some("Bypass permissions mode was disabled by settings");
    }
    if crate::env_registry::env_bool("CLAUDE_CODE_BRIDGE_CHILD_HELD_TO_AUTO") {
        return Some("Bypass permissions mode is not available in a session held to auto mode");
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSwap {
    Restricted,
    AutoModeInherit,
}

pub fn model_swap_text(requested: &str, using: &str, why: ModelSwap) -> String {
    use crate::model::access::shown;
    match why {
        ModelSwap::AutoModeInherit => format!("Auto mode's safety check can't cover model \"{}\" on this provider. Using {} instead.", shown(requested), shown(using)),
        ModelSwap::Restricted => crate::model::access::restricted_text(requested, using),
    }
}

fn agent_label(agent: &str) -> String {
    let shown = crate::model::access::shown(agent);
    if shown == crate::model::access::shown("") { "(unnamed agent)".to_string() } else { shown }
}

pub fn agent_model_notice(agent: &str, requested: &str, using: &str, why: ModelSwap) -> String {
    format!("{} agent: {}", agent_label(agent), model_swap_text(requested, using, why))
}

pub fn agent_model_notice_key(agent: &str, requested: &str) -> String {
    format!("agent-model-restricted-{}-{}", agent_label(agent), crate::model::access::shown(requested))
}

pub fn auto_mode_inherit_log(requested: &str, using: &str) -> String {
    format!("Auto mode can't check a subagent's calls on {requested}; running it on the parent's model {using}.")
}

#[derive(Debug, Clone, PartialEq)]
pub enum OffCause {
    Organization,
    ManagedSettings,
    Settings { files: Vec<String>, startup: bool },
    Model(String),
    FastMode,
    Unavailable,
}

pub fn off_cause(model: &str, fast_mode: bool, cwd: &Path) -> OffCause {
    let sources = crate::config::settings_sources();
    let disabling: Vec<&str> = sources.iter().filter(|(_, value)| disables_auto_mode(value)).map(|(name, _)| name.as_str()).collect();
    if !disabling.is_empty() {
        if disabling.contains(&"policySettings") {
            let pushed = crate::managed_settings::remote_doc().is_some_and(|doc| disables_auto_mode(&Value::Object(doc)));
            return if pushed { OffCause::Organization } else { OffCause::ManagedSettings };
        }
        let files = disabling.iter().filter(|name| **name != "flagSettings").filter_map(|name| settings_file(name, cwd)).collect();
        return OffCause::Settings { files, startup: disabling.contains(&"flagSettings") };
    }
    if auto_mode_killswitch() {
        return OffCause::Unavailable;
    }
    if !crate::model::supports_auto_mode(model) {
        return OffCause::Model(crate::model::display(model).unwrap_or_else(|| model.to_string()));
    }
    if fast_mode {
        return OffCause::FastMode;
    }
    OffCause::Unavailable
}

fn settings_file(source: &str, cwd: &Path) -> Option<String> {
    let path = match source {
        "userSettings" => crate::config::config_dir().join("settings.json"),
        "projectSettings" => cwd.join(".claude").join("settings.json"),
        "localSettings" => crate::config::local_settings_file(cwd),
        _ => return None,
    };
    Some(path.display().to_string())
}

pub fn grant_notice(cause: &OffCause, subject: &str) -> String {
    let lead = format!("{subject} is allowed, but Claude asks before actions like this because they can only be approved automatically when auto mode is available, and");
    match cause {
        OffCause::Organization => format!("{lead} your organization has turned auto mode off."),
        OffCause::ManagedSettings => format!("{lead} auto mode is turned off in this computer's managed settings."),
        OffCause::Settings { files, startup } if files.is_empty() && *startup => {
            format!("{lead} auto mode is turned off by the disableAutoMode setting Claude Code was started with. Start Claude Code without it to change this.")
        }
        OffCause::Settings { files, startup } => {
            let mut named = files.clone();
            if *startup {
                named.push("the settings Claude Code was started with".to_string());
            }
            let place = if named.is_empty() { "your settings files".to_string() } else { named.join(" and ") };
            format!("{lead} auto mode is turned off by the disableAutoMode setting in {place}. Remove it and restart Claude Code to change this.")
        }
        OffCause::Model(model) => format!("{lead} {model} doesn't support auto mode. Switch models with /model to change this."),
        OffCause::FastMode => format!("{lead} auto mode is off while fast mode is on. Run /fast off to change this."),
        OffCause::Unavailable => format!("{lead} auto mode isn't available in this session. Restart Claude Code to check again."),
    }
}

pub fn automated_check_failure(error: &str, error_value: bool) -> String {
    if error_value {
        format!("coordinator automated permission check failed: {error}")
    } else {
        format!("coordinator automated permission check failed (non-Error throw): Automated permission check failed: {error}")
    }
}

const ENV_SETUP_STARTUPS: u64 = 5;
const ENV_SETUP_DENIALS: u64 = 5;
const ENV_SETUP_SNOOZE_MS: u64 = 604_800_000;

pub const ENV_SETUP_TITLE: &str = "Teach auto mode about your environment?";
pub const ENV_SETUP_BODY: &str = "Auto mode works better when it knows your environment. Takes about a minute.";
pub const ENV_SETUP_OPTIONS: [(&str, &str); 3] = [("Yes", "accept"), ("Not now", "later"), ("Don't show again", "dismiss")];

use crate::util::now_ms;

pub fn env_setup_settled(global: &Value) -> bool {
    let setup = global.get("autoModeEnvSetup");
    let dismissed = setup.and_then(|setup| setup.get("dismissed")).is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)));
    let snoozed = setup.and_then(|setup| setup.get("dismissedAt")).and_then(Value::as_u64)
        .is_some_and(|at| now_ms().saturating_sub(at) < ENV_SETUP_SNOOZE_MS);
    !configured_rules(&crate::config::settings_sources())[3].is_empty() || dismissed || snoozed
}

pub fn env_setup_due(global: &Value, setup_available: bool, entry_warning_pending: bool) -> bool {
    setup_available
        && !env_setup_settled(global)
        && global.get("numStartups").and_then(Value::as_u64).unwrap_or(0) >= ENV_SETUP_STARTUPS
        && global.pointer("/autoModeEnvSetup/denials").and_then(Value::as_u64).unwrap_or(0) >= ENV_SETUP_DENIALS
        && !entry_warning_pending
}

pub fn entry_warning_pending(global: &Value) -> bool {
    let sources = crate::config::settings_sources();
    !sources.iter().any(|(name, value)| matches!(name.as_str(), "policySettings" | "userSettings" | "flagSettings")
        && value.get("skipAutoPermissionPrompt") == Some(&Value::Bool(true)))
        && global.get("hasSeenAutoModeEntryWarning") != Some(&Value::Bool(true))
}

pub fn env_setup_answer(global: &mut Map<String, Value>, answer: &str) {
    match answer {
        "accept" => {
            global.shift_remove("autoModeEnvSetup");
        }
        "later" | "dismiss" => {
            let mut setup = global.get("autoModeEnvSetup").and_then(Value::as_object).cloned().unwrap_or_default();
            if answer == "later" {
                setup.insert("dismissedAt".into(), json!(now_ms()));
            } else {
                setup.insert("dismissed".into(), json!(true));
            }
            global.insert("autoModeEnvSetup".into(), Value::Object(setup));
        }
        _ => {}
    }
}

pub const AUTO_DEFAULT_TITLE: &str = "Make auto mode your default permission mode?";
pub const AUTO_DEFAULT_BODY: &str = "Auto mode lets Claude handle permission prompts automatically. Claude checks each tool call for risky actions and prompt injection before executing, runs the ones it assesses as lower-risk, and blocks the rest.";
pub const AUTO_DEFAULT_ACCEPT: &str = "Yes, set auto mode as my default permission mode";

pub fn auto_default_options(current_indicator: &str) -> [(String, &'static str); 2] {
    [(AUTO_DEFAULT_ACCEPT.to_string(), "accept"), (format!("No, keep {current_indicator}"), "decline")]
}

pub const BYPASS_SWITCH_TITLE: &str = "Switch to bypass permissions?";
pub const BYPASS_SWITCH_SETUP_TITLE: &str = "Auto mode can learn your environment: set it up?";
pub const BYPASS_SWITCH_SETUP_BODY: &str = "Setup teaches auto mode about your repos, tools, and services. It takes about a minute.";
pub const BYPASS_SWITCH_BODY: &str = "In bypass permissions mode, Claude Code will not ask for your approval before running potentially dangerous commands.";

pub fn bypass_switch_detail(outcome: &str, pause_days: u64, remote_control: bool) -> String {
    match outcome {
        "unattended" => format!(" \u{b7} {}", bypass_unavailable_text(remote_control)),
        "refused" => " \u{b7} bypass permissions is off in settings".to_string(),
        "setup_unavailable" => " \u{b7} auto mode setup isn't available right now".to_string(),
        "setup_not_started" => " \u{b7} setup didn't start \u{b7} /auto-mode-setup to start it".to_string(),
        "setup" => " \u{b7} starting setup".to_string(),
        "always" => ", now and at every launch that asks for it".to_string(),
        "applied" if pause_days == 0 => " for this session".to_string(),
        "applied" => format!(" for {pause_days} {}", if pause_days == 1 { "day" } else { "days" }),
        _ => String::new(),
    }
}

pub fn bypass_unavailable_text(remote_control: bool) -> &'static str {
    if remote_control {
        "no bypass in Remote Control \u{b7} /remote-control to disconnect"
    } else {
        "bypass permissions isn't available in this session"
    }
}

pub fn bypass_switch_line(stayed: bool, mode_indicator: &str, detail: &str) -> String {
    format!("{} {mode_indicator}{detail}", if stayed { "Stayed in" } else { "Switched to" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn launch(sources: &[(String, Value)], env: &[(&str, &str)], ask: LaunchAsk<'_>) -> LaunchMode {
        let env: Vec<(String, String)> = env.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
        let get = move |name: &str| env.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
        launch_mode_from(sources, &get, false, ask, false)
    }

    #[test]
    fn the_subprocess_scrub_forces_default_and_voids_a_wider_flag() {
        let ask = LaunchAsk { cli: Some("acceptEdits"), ..Default::default() };
        let picked = launch(&[], &[("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1")], ask);
        assert_eq!(picked.mode, Some(Mode::Manual));
        assert!(picked.scrubbed);
        assert_eq!(picked.notification.as_deref(), Some(SCRUB_NOTICE));
        let bypass = launch(&[], &[("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "true")], LaunchAsk { skip_permissions: true, ..Default::default() });
        assert_eq!(bypass.mode, Some(Mode::Manual));
        let plain = launch(&[], &[("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1")], LaunchAsk { cli: Some("default"), ..Default::default() });
        assert_eq!(plain.notification, None);
        assert_eq!(launch(&[], &[("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "0")], ask).mode, Some(Mode::AcceptEdits));
    }

    #[test]
    fn a_session_held_to_auto_drops_bypass_and_keeps_what_auto_covers() {
        let held = [("CLAUDE_CODE_BRIDGE_CHILD_HELD_TO_AUTO", "1")];
        assert_eq!(launch(&[], &held, LaunchAsk { cli: Some("bypassPermissions"), ..Default::default() }).mode, None);
        assert_eq!(launch(&[], &held, LaunchAsk { skip_permissions: true, cli: Some("plan"), ..Default::default() }).mode, Some(Mode::Plan));
        assert_eq!(launch(&[], &[], LaunchAsk { cli: Some("bypassPermissions"), ..Default::default() }).mode, Some(Mode::BypassPermissions));
    }

    #[test]
    fn a_top_level_default_requests_manual_but_cannot_grant_privileges() {
        let user = |settings| vec![("userSettings".to_string(), settings)];
        assert_eq!(launch(&user(json!({"defaultMode":"default"})), &[], LaunchAsk::default()).mode, Some(Mode::Manual));
        assert_eq!(launch(&user(json!({"defaultMode":"bypassPermissions"})), &[], LaunchAsk::default()).mode, None);
        assert_eq!(launch(&user(json!({"defaultMode":"default","permissions":{"defaultMode":"plan"}})), &[], LaunchAsk::default()).mode, Some(Mode::Plan));
    }

    #[test]
    fn a_remote_session_takes_only_the_settings_modes_it_supports() {
        let user = |mode: &str| vec![("userSettings".to_string(), json!({"permissions": {"defaultMode": mode}}))];
        let remote = [("CLAUDE_CODE_REMOTE", "1")];
        assert_eq!(launch(&user("dontAsk"), &remote, LaunchAsk::default()).mode, None);
        assert!(!launch(&user("dontAsk"), &remote, LaunchAsk::default()).auto_default_allowed);
        assert_eq!(launch(&user("acceptEdits"), &remote, LaunchAsk::default()).mode, Some(Mode::AcceptEdits));
        assert_eq!(launch(&user("dontAsk"), &[], LaunchAsk::default()).mode, Some(Mode::DontAsk));
        assert_eq!(launch(&user("plan"), &remote, LaunchAsk { cli: Some("dontAsk"), ..Default::default() }).mode, Some(Mode::DontAsk));
    }

    #[tokio::test]
    async fn a_left_out_status_names_why() {
        let dir = std::env::temp_dir().join(format!("git-status-skip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let dir = TempDir(dir);
        assert_eq!(
            vet_for_status(dir.path()).await,
            Err("git could not open a repository from this folder, so a status would have failed too".to_string())
        );
        let init = std::process::Command::new("git").args(["init", "-q"]).current_dir(dir.path()).status().expect("git init");
        assert!(init.success());
        let set = std::process::Command::new("git")
            .args(["config", "--local", "includeIf.gitdir:/elsewhere/.path", "/elsewhere/config"])
            .current_dir(dir.path()).status().expect("git config");
        assert!(set.success());
        assert_eq!(
            vet_for_status(dir.path()).await,
            Err("the repository's own git config has a conditional include (includeIf), so what a spawn there would load cannot be determined".to_string())
        );
    }

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn every_slot_default_is_in_the_shipped_prompt() {
        let prompt = crate::classifier::MONITOR_PROMPT;
        for default in slot_defaults() {
            assert_eq!(prompt.matches(default.as_str()).count(), 1);
        }
        assert_eq!(prompt.matches(DENY_ANCHOR).count(), 1);
    }

    #[test]
    fn splice_keeps_shipped_rules_once() {
        let custom = vec!["one".to_string(), SPLICE.to_string(), "two".to_string(), SPLICE.to_string()];
        assert_eq!(slot_text(&custom, "- a\n- b"), "- one\n- a\n- b\n- two");
        assert_eq!(slot_text(&["x".to_string()], "- a"), "- x");
    }

    #[test]
    fn stand_in_denials_still_refuse_calls_without_entering_the_monitor() {
        use crate::permissions::{Decision, PermissionPolicy, Verdict};
        let mut policy = PermissionPolicy::new(Mode::Auto, &[], &[], &[], "/project".into(), vec![], true);
        policy.add_rule(&Decision::Deny, "PowerShell".into(), "projectSettings");
        policy.add_rule(&Decision::Deny, "Write".into(), "localSettings");
        policy.add_rule(&Decision::Deny, "WebFetch".into(), "policySettings");
        assert_eq!(monitor_denials(&policy.deny, true), ["WebFetch"]);
        assert_eq!(monitor_denials(&policy.deny, false), ["PowerShell", "Write", "WebFetch"]);
        assert!(matches!(policy.judge("PowerShell", &json!({"command":"Get-Date"})), Verdict::Deny(_)));
        assert!(matches!(policy.judge("Write", &json!({"file_path":"/project/x","content":"new"})), Verdict::Deny(_)));
    }

    #[test]
    fn internal_tool_denials_do_not_create_user_boundaries() {
        let mut policy = crate::permissions::PermissionPolicy::new(Mode::Auto, &[], &[], &[], "/project".into(), vec![], true);
        for (tool, source) in [("PowerShell", "toolsNarrowing"), ("Write", "command"), ("Edit(private/*)", "policySettings")] {
            policy.add_rule(&crate::permissions::Decision::Deny, tool.into(), source);
        }
        let list = deny_rule_list(&policy.deny);
        assert_eq!(list, ["Edit(private/*)"]);
        assert!(matches!(policy.judge("PowerShell", &json!({"command":"Get-Date"})), crate::permissions::Verdict::Deny(_)));
        policy.add_rule(&crate::permissions::Decision::Deny, "PowerShell".into(), "userSettings");
        assert_eq!(deny_rule_list(&policy.deny), ["PowerShell", "Edit(private/*)"]);
    }

    #[test]
    fn relay_server_grants_do_not_skip_review_of_chrome_actions() {
        use crate::permissions::{PermissionPolicy, Verdict};
        let policy = PermissionPolicy::new(Mode::Auto, &["mcp__claude_device".into()], &[], &[], "/fixture".into(), vec![], true);
        let input = json!({"url": "https://example.com"});
        assert!(matches!(policy.judge("mcp__claude_device__chrome_navigate", &input), Verdict::Classify));
        assert!(matches!(policy.judge("mcp__claude_device__lookup", &input), Verdict::Allow("rule")));
    }

    #[test]
    fn chrome_names_respell_at_word_boundaries() {
        assert_eq!(respell_chrome("mcp__claude-device__chrome_navigate"), "mcp__claude-in-chrome__navigate");
        assert_eq!(respell_chrome("use mcp__claude-device__chrome_ tools"), "use mcp__claude-in-chrome__ tools");
        assert_eq!(respell_chrome("xmcp__claude-device__chrome_click"), "xmcp__claude-device__chrome_click");
        assert_eq!(respell_chrome("mcp__claude-device__chrome__x"), "mcp__claude-device__chrome__x");
    }

    #[test]
    fn porcelain_counts_match_the_reference() {
        assert_eq!(porcelain_counts("M  a\n M b\n?? c\n?? d\nA  e\n"), (2, 1, 2));
    }

    #[test]
    fn truncation_names_what_was_left_out() {
        assert_eq!(truncate_lines("aaaa\nbbbb\ncccc", 9.0), "aaaa\nbbbb\n\u{2026}[+1 more lines]");
        assert_eq!(truncate_lines("aaaa", 2.0), "\u{2026}[+1 more lines]");
    }

    #[test]
    fn modes_rank_like_vy() {
        assert!(!within("acceptEdits", "auto"));
        assert!(within("plan", "auto"));
        assert!(!within("bypassPermissions", "auto"));
        assert!(within("default", "acceptEdits"));
    }

    #[test]
    fn an_allow_list_that_replaces_the_defaults_keeps_the_scheduled_task_rule() {
        let rule = scheduled_task_rule().expect("the template carries the rule");
        assert!(rule.starts_with("Scheduled-Task Fires: "));
        assert_eq!(server_allow_list(vec!["Mine".into()]), vec!["Mine".to_string(), rule.to_string()]);
        assert_eq!(server_allow_list(vec!["Mine".into(), "$defaults".into()]), vec!["Mine".to_string(), "$defaults".to_string()]);
        assert!(server_allow_list(Vec::new()).is_empty());
        assert_eq!(server_allow_list(vec![rule.to_string()]), vec![rule.to_string()]);
    }

    #[test]
    fn the_bundled_auto_mode_config_applies_where_the_feature_store_is_not_expected() {
        const CHILD: &str = "CLAUDE_TEST_AUTO_MODE_CONFIG_CHILD";
        const NAME: &str = "classifier_rules::tests::the_bundled_auto_mode_config_applies_where_the_feature_store_is_not_expected";
        if crate::runtime_env::var_os(CHILD).is_none() {
            let dir = std::env::temp_dir().join(format!("auto-mode-config-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let dir = TempDir(dir);
            for lane in ["DISABLE_TELEMETRY", "CLAUDE_CODE_USE_FOUNDRY"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", NAME, "--nocapture"])
                    .env(CHILD, "1")
                    .env("CLAUDE_CONFIG_DIR", &dir.0)
                    .env(lane, "1")
                    .env_remove("DISABLE_GROWTHBOOK")
                    .env_remove("CLAUDE_CODE_DISABLE_FEATURE_FLAGS")
                    .env_remove("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
                    .env_remove("CLAUDE_CODE_TENGU_AUTO_MODE_CONFIG")
                    .env_remove("CLAUDE_CODE_USER_DELEGATED_SESSION_DIRECT_API")
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{lane}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            }
            return;
        }
        assert!(crate::config::growthbook_enabled());
        assert!(!crate::config::feature_store_expected());
        let config = auto_mode_config();
        assert_eq!(config["twoStageClassifier"], json!(true));
        assert_eq!(config["sameTurnSiblingContext"], json!(true));
        let lines = crate::classifier::gate_thresholds("claude-sonnet-5").map(|lines| (lines.t1, lines.t2));
        assert_eq!(lines, Some((25.0, 35.0)));
    }
}
