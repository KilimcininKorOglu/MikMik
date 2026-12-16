use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

use crate::api::{ContentBlock, Message};
use crate::config;
use crate::tools::Runtime;

const RULE_SOURCES: [&str; 11] = [
    "userSettings",
    "projectSettings",
    "localSettings",
    "flagSettings",
    "policySettings",
    "cliArg",
    "command",
    "session",
    "toolsNarrowing",
    "mcpServerPolicy",
    "hostCredential",
];

const AUTO_MODE_SOURCES: [&str; 3] = ["userSettings", "flagSettings", "policySettings"];

pub(crate) fn for_query(rt: &Runtime, messages: &[Message]) -> Option<Value> {
    let judges = rt.policy.lock().unwrap().classifier_judges();
    (judges && crate::classifier::server::role(&rt.api) != crate::classifier::server::Role::Off)
        .then(|| json!([{"type": "dangerous_tool_use", "classifier_context": classifier_context(rt, messages)}]))
}

fn classifier_context(rt: &Runtime, messages: &[Message]) -> Value {
    let live = rt.cwd();
    let mode = rt.policy.lock().unwrap().mode;
    let home = home_dir();
    let sources = config::settings_sources();

    let mut context = Map::new();
    context.insert("v".into(), json!(1));
    context.insert("permission_mode".into(), json!(mode.as_str()));
    context.insert("platform".into(), json!(platform()));
    context.insert("live_cwd".into(), json!(live.display().to_string()));
    context.insert("home_dir".into(), json!(home.display().to_string()));

    let mut roots = Map::new();
    for source in RULE_SOURCES {
        roots.insert(
            source.to_string(),
            json!(source_root(source, &live).display().to_string()),
        );
    }
    context.insert("rule_roots".into(), Value::Object(roots));

    let mut additional = Vec::new();
    for dir in &rt.additional_dirs {
        additional.push(json!({
            "path": dir.display().to_string(),
            "resolved": resolved(dir),
            "source": "cliArg",
        }));
    }
    context.insert(
        "trusted_directories".into(),
        json!({
            "primary": {
                "path": live.display().to_string(),
                "resolved": resolved(&live),
            },
            "additional": additional,
            "network": [],
            "block_reads_outside_working_directories": false,
        }),
    );

    // Use the active policy: /cd replaces the project rules, while unrelated
    // settings reads can repopulate the global settings cache for another cwd.
    {
        let policy = rt.policy.lock().unwrap();
        let entries = |rules: &[crate::permissions::Rule], allowing: bool| {
            rules.iter().filter(|rule| {
                RULE_SOURCES.contains(&rule.source)
                    && !(allowing && crate::permissions::allow_rule_unused_in(&rule.tool, rule.spec.as_deref(), "auto"))
            }).map(|rule| rule_entry(&rule.raw, rule.source, &live)).collect::<Vec<_>>()
        };
        context.insert("rules".into(), json!({
            "allow": entries(&policy.allow, true),
            "deny": entries(&policy.deny, false),
            "ask": entries(&policy.ask, false),
        }));
    }

    let mut auto_allow = Vec::new();
    let mut auto_soft = Vec::new();
    let mut auto_hard = Vec::new();
    let mut auto_env = Vec::new();
    let mut classify_all_shell = false;
    for source in AUTO_MODE_SOURCES {
        let Some(auto) = source_settings(&sources, source).and_then(|s| s.get("autoMode")) else {
            continue;
        };
        let strings = |key: &str| -> Vec<String> {
            auto.get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        auto_allow.extend(strings("allow"));
        auto_soft.extend(strings("soft_deny"));
        auto_hard.extend(strings("hard_deny"));
        auto_env.extend(strings("environment"));
        if auto.get("classifyAllShell") == Some(&Value::Bool(true)) {
            classify_all_shell = true;
        }
    }
    context.insert(
        "auto_mode".into(),
        json!({
            "allow": crate::classifier_rules::server_allow_list(auto_allow),
            "soft_deny": auto_soft,
            "hard_deny": auto_hard,
            "environment": auto_env,
        }),
    );

    context.insert("artifact_consent_holdback".into(), json!(false));
    context.insert(
        "case_insensitive_paths".into(),
        json!(platform() == "windows"),
    );
    context.insert("restricted".into(), json!(false));
    context.insert("is_remote_mode".into(), json!(false));
    context.insert("classify_all_shell".into(), json!(classify_all_shell));
    context.insert(
        "user_identity".into(),
        json!(crate::classifier_rules::user_identity(&live)),
    );
    context.insert("git_state".into(), git_state(&live));
    let (authors, reminders) = if rt.interactive && rt.depth == 0 {
        text_provenance(messages)
    } else {
        Default::default()
    };
    if !reminders.is_empty() {
        context.insert("system_reminders".into(), Value::Array(reminders));
    }
    if crate::config::growthbook_feature("tengu_tidal_sparrow").and_then(|value| value.as_bool()).unwrap_or(true) {
        context.insert("classifier_facts".into(), json!({ "bashPrescreenRetry": "true" }));
    }
    if !classify_all_shell {
        context.insert("refused_calls".into(), json!([]));
    }
    context.insert("text_provenance".into(), json!({"unknown": "off", "authors": authors}));

    Value::Object(context)
}

fn text_provenance(messages: &[Message]) -> (Vec<Value>, Vec<Value>) {
    use crate::transcript::sha256_prefix;
    let mut authors = Vec::new();
    let mut reminders = Vec::new();
    let mut call = "";
    let mut prose = None;
    let mut occurrences = std::collections::HashMap::new();
    let mut marked = Vec::new();
    // Equal text is numbered within the interval after each tool call. Count
    // even unmarked copies so a mark cannot be transferred to another block.
    for message in messages {
        let mut typed = message.typed_digest;
        for block in &message.content {
            if message.role == "assistant" {
                match block {
                    ContentBlock::ToolUse { id, .. } => call = id,
                    ContentBlock::Text { text, .. } if !text.trim().is_empty() => prose = Some(text.as_str()),
                    _ => {}
                }
                continue;
            }
            let ContentBlock::Text { text, .. } = block else { continue };
            if message.role != "user" || text.starts_with("<system-reminder") || text.trim().is_empty() {
                continue;
            }
            let text = text.as_str();
            let count = occurrences.entry((call, text)).or_insert(0usize);
            let index = *count;
            *count += 1;
            let previous = prose.take();
            let author = if typed.is_some_and(|hash| hash.as_ref() == ring::digest::digest(&ring::digest::SHA256, text.as_bytes()).as_ref()) {
                typed = None;
                if let Some(reply) = previous {
                    let reply = reply.trim_end();
                    let id = sha256_prefix(&format!("{}:{call}{}:{reply}{}", call.len(), reply.len(), text.trim_end()), 32);
                    reminders.push(json!({"id": id, "provenance": "human_reply"}));
                }
                "typed"
            } else if text == crate::tui::LOCAL_COMMAND_CAVEAT {
                "app"
            } else if text.starts_with("<local-command-stdout>") || text.starts_with("<local-command-stderr>") {
                "other"
            } else {
                continue;
            };
            marked.push((call, text, index, author));
        }
    }
    for (call, text, index, author) in marked {
        let total = occurrences[&(call, text)];
        let id = sha256_prefix(&format!("vouched_text:{}:{call}#{index}/{total}:{text}", call.len()), 32);
        authors.push(json!({"id": id, "author": author}));
    }
    (authors, reminders)
}

fn platform() -> String {
    match std::env::consts::OS {
        "macos" => "macos".to_string(),
        other => other.to_string(),
    }
}

fn home_dir() -> PathBuf {
    crate::platform::home_dir().unwrap_or_default()
}

fn source_root(source: &str, cwd: &Path) -> PathBuf {
    match source {
        "userSettings" => config::config_dir(),
        _ => cwd.to_path_buf(),
    }
}

fn source_settings<'a>(sources: &'a [(String, Value)], source: &str) -> Option<&'a Value> {
    sources
        .iter()
        .find(|(name, _)| name == source)
        .map(|(_, value)| value)
}

fn resolved(path: &Path) -> Vec<String> {
    let mut out = vec![path.display().to_string()];
    if let Ok(canonical) = crate::platform::canonicalize(path) {
        let canonical = canonical.display().to_string();
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    out
}

fn rule_entry(rule: &str, source: &str, cwd: &Path) -> Value {
    let mut entry = json!({ "rule": rule, "source": source });
    let Some(open) = rule.find('(') else {
        return entry;
    };
    if !rule.ends_with(')') {
        return entry;
    }
    let tool = &rule[..open];
    if tool != "Read" && tool != "Edit" {
        return entry;
    }
    let content = &rule[open + 1..rule.len() - 1];
    let (root, name) = if let Some(rest) = content.strip_prefix("//") {
        (Some(PathBuf::from("/")), rest)
    } else if let Some(rest) = content.strip_prefix("~/") {
        (Some(home_dir()), rest)
    } else if let Some(rest) = content.strip_prefix('/') {
        (Some(source_root(source, cwd)), rest)
    } else {
        (None, content)
    };
    let map = entry.as_object_mut().unwrap();
    map.insert(
        "root".into(),
        root.as_ref().map(|r| json!(r.display().to_string()))
            .unwrap_or(Value::Null),
    );
    let pattern = strip_glob(name);
    map.insert("pattern".into(), if root.is_none() {
        json!(pattern.strip_prefix("./").unwrap_or(pattern))
    } else {
        json!(format!("/{pattern}"))
    });
    entry
}

fn strip_glob(pattern: &str) -> &str {
    pattern.strip_suffix("/**").unwrap_or(pattern)
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = crate::sandbox::helper_env::launch(crate::platform::command("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}

fn repo_visibility() -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_EVAL_CONFINED") {
        return false;
    }
    if let Some(flag) = config::env_flag("CLAUDE_CODE_AUTO_MODE_REPO_VISIBILITY") {
        return flag;
    }
    match config::growthbook_feature("tengu_auto_mode_config") {
        Some(rollout) => rollout.get("repoVisibility") == Some(&Value::Bool(true)),
        None => !config::feature_store_expected(),
    }
}

fn git_state(cwd: &Path) -> Value {
    let reports_visibility = repo_visibility();
    let Some(root) = git(cwd, &["rev-parse", "--show-toplevel"]).map(|s| s.trim().to_string())
    else {
        return json!({
            "cwd": cwd.display().to_string(),
            "root": null,
            "branch": null,
            "default_branch": null,
            "status": null,
            "visibility": if reports_visibility { empty_visibility() } else { Value::Null },
            "error": "not_a_repo",
        });
    };
    let branch = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|b| !b.is_empty());

    let remotes = remote_config(cwd);
    let parsed = parse_remotes(&remotes);
    let origin = parsed
        .iter()
        .find(|entry| entry.name == "origin")
        .map(|entry| {
            json!({
                "host": entry.value["host"],
                "remote": entry.value["remote"],
                "visibility": entry.value["visibility"],
            })
        });
    let push_remote = remotes
        .branch_remote(branch.as_deref())
        .or(remotes.push_default.clone())
        .unwrap_or_else(|| "origin".into());
    let mut cache: Vec<Value> = Vec::new();
    for entry in &parsed {
        if !cache.iter().any(|c| c == &entry.cache) {
            cache.push(entry.cache.clone());
        }
    }

    let mut state = Map::new();
    state.insert("cwd".into(), json!(cwd.display().to_string()));
    state.insert("root".into(), json!(root));
    state.insert("branch".into(), json!(branch));
    state.insert("default_branch".into(), Value::Null);

    // A request advertises repository identity and visibility, not a
    // speculative working-tree scan. Git state checks run on demand.
    state.insert("status".into(), Value::Null);
    state.insert("visibility".into(), if reports_visibility {
        json!({
            "origin": origin,
            "push_remote": push_remote,
            "remotes": parsed.iter().map(|e| e.value.clone()).collect::<Vec<_>>(),
            "visibility_cache": cache,
        })
    } else {
        Value::Null
    });
    Value::Object(state)
}

fn empty_visibility() -> Value {
    json!({
        "origin": null,
        "push_remote": null,
        "remotes": [],
        "visibility_cache": [],
    })
}

struct RemoteConfig {
    remotes: Vec<(String, Vec<String>, Vec<String>)>,
    branch_remotes: Vec<(String, String)>,
    push_default: Option<String>,
}

impl RemoteConfig {
    fn branch_remote(&self, branch: Option<&str>) -> Option<String> {
        let branch = branch?;
        if branch == "HEAD" {
            return None;
        }
        self.branch_remotes
            .iter()
            .find(|(name, _)| name == branch)
            .map(|(_, remote)| slug(remote))
    }
}

fn remote_config(cwd: &Path) -> RemoteConfig {
    let mut config = RemoteConfig {
        remotes: Vec::new(),
        branch_remotes: Vec::new(),
        push_default: None,
    };
    let Some(raw) = git(
        cwd,
        &[
            "config",
            "-z",
            "--get-regexp",
            "^(remote\\..+\\.(url|pushurl)|remote\\.pushdefault|branch\\..+\\.remote)$",
        ],
    ) else {
        return config;
    };
    for record in raw.split('\0') {
        let Some((key, value)) = record.split_once('\n') else {
            continue;
        };
        let value = value.trim_end_matches('\n').to_string();
        if key == "remote.pushdefault" {
            config.push_default = Some(slug(&value));
        } else if let Some(rest) = key.strip_prefix("remote.") {
            if let Some((name, kind)) = rest.rsplit_once('.') {
                let index = match config.remotes.iter().position(|(n, _, _)| n == name) {
                    Some(index) => index,
                    None => {
                        config.remotes.push((name.to_string(), Vec::new(), Vec::new()));
                        config.remotes.len() - 1
                    }
                };
                let entry = &mut config.remotes[index];
                match kind {
                    "url" => entry.1.push(value),
                    "pushurl" => entry.2.push(value),
                    _ => {}
                }
            }
        } else if let Some(rest) = key.strip_prefix("branch.") {
            if let Some((name, _)) = rest.rsplit_once('.') {
                config
                    .branch_remotes
                    .push((name.to_string(), value.to_string()));
            }
        }
    }
    config
}

struct ParsedRemote {
    name: String,
    value: Value,
    cache: Value,
}

fn parse_remotes(config: &RemoteConfig) -> Vec<ParsedRemote> {
    let mut out = Vec::new();
    let mut names: Vec<&(String, Vec<String>, Vec<String>)> = config.remotes.iter().collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, urls, pushurls) in names {
        let urls = if pushurls.is_empty() { urls } else { pushurls };
        let mut seen: Vec<String> = Vec::new();
        for url in urls {
            let Some((host, owner, repo)) = parse_remote_url(url) else {
                continue;
            };
            let slug = slug(&format!("{owner}/{repo}"));
            let key = format!("{host}/{slug}");
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            out.push(ParsedRemote {
                name: name.clone(),
                value: json!({ "name": name, "host": host, "remote": slug, "visibility": "unknown" }),
                cache: json!({ "host": host, "remote": slug, "visibility": "unknown" }),
            });
        }
    }
    out
}

fn parse_remote_url(url: &str) -> Option<(String, String, String)> {
    let url = url.trim();
    let (host, owner, repo) = if let Some(rest) = url.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        let (owner, repo) = path.split_once('/')?;
        (host.to_string(), owner.to_string(), repo.to_string())
    } else {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .or_else(|| url.strip_prefix("ssh://"))
            .or_else(|| url.strip_prefix("git://"))?;
        let rest = match rest.rsplit_once('@') {
            Some((_, tail)) => tail,
            None => rest,
        };
        let (host, path) = rest.split_once('/')?;
        let (owner, repo) = path.split_once('/')?;
        let host = if url.starts_with("https://") || url.starts_with("http://") {
            host.to_string()
        } else {
            host.split(':').next()?.to_string()
        };
        (host, owner.trim_matches('/').to_string(), repo.to_string())
    };
    let repo = repo
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_string();
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some((host, owner, repo))
}

fn slug(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
        .take(128)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Message {
        let mut message = Message::user(text);
        message.typed_digest = Some(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()));
        message
    }

    #[test]
    fn author_marks_are_bound_to_input_bytes_and_occurrence() {
        let mut changed = typed("hello");
        changed.content[0] = ContentBlock::text("rewritten");
        let (authors, replies) = text_provenance(&[Message::user("hello"), changed, typed("hello")]);
        assert_eq!(authors, [json!({"id": "944d7b98a7b1b86d4e813a4d51632809", "author": "typed"})]);
        assert!(replies.is_empty());
    }

    #[test]
    fn reply_and_author_use_distinct_wire_ids() {
        let (authors, replies) = text_provenance(&[
            typed("hello"),
            Message::assistant_blocks(vec![ContentBlock::text("Finished fixture.")]),
            typed("Inspect the second fixture file"),
        ]);
        assert_eq!(authors, [
            json!({"id":"09a13213b98d0a6f42af0020d39bfc2d","author":"typed"}),
            json!({"id":"6d345bb2a33128937b1295006929f8b4","author":"typed"}),
        ]);
        assert_eq!(replies, [json!({"id":"dedc72d16c4d27a20619f3e7967c0d04","provenance":"human_reply"})]);
    }

    #[test]
    fn rule_patterns_match_the_reference() {
        let cwd = Path::new("/work");
        let cases = [
            ("Read(//tmp/**)", Some("/"), "/tmp"),
            ("Read(/etc/**)", Some("/work"), "/etc"),
            ("Edit(//a/b/*.md)", Some("/"), "/a/b/*.md"),
            ("Read(rel/**)", None, "rel"),
            ("Read(./AGENTS.md)", None, "AGENTS.md"),
        ];
        for (rule, root, pattern) in cases {
            let entry = rule_entry(rule, "projectSettings", cwd);
            let expected = match root {
                Some(root) => json!({ "rule": rule, "source": "projectSettings", "root": root, "pattern": pattern }),
                None => json!({ "rule": rule, "source": "projectSettings", "root": null, "pattern": pattern }),
            };
            assert_eq!(entry, expected);
        }
    }

    #[test]
    fn non_path_rules_carry_no_location() {
        assert_eq!(
            rule_entry("Bash(ls:*)", "userSettings", Path::new("/work")),
            json!({ "rule": "Bash(ls:*)", "source": "userSettings" })
        );
    }

    #[test]
    fn remote_urls_parse_to_host_and_slug() {
        let cases = [
            ("https://github.com/example/sample.git", Some(("github.com", "example", "sample"))),
            ("git@github.com:example/sample.git", Some(("github.com", "example", "sample"))),
            ("ssh://git@github.com:22/example/sample.git", Some(("github.com", "example", "sample"))),
            ("/local/path", None),
        ];
        for (url, expected) in cases {
            let parsed = parse_remote_url(url);
            let borrowed = parsed
                .as_ref()
                .map(|(host, owner, repo)| (host.as_str(), owner.as_str(), repo.as_str()));
            assert_eq!(borrowed, expected, "{url}");
        }
    }

    #[test]
    fn slugs_keep_only_reference_characters() {
        assert_eq!(slug("Example/Sample!.git"), "Example/Sample.git");
        assert_eq!(slug(&"a".repeat(300)).len(), 128);
    }
}
