use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::super::notifications::{Notification, Priority, Tone};
use super::dialogs::PluginOffer;
use super::Ask;

const HINT_PREFIX: &str = "<claude-code-hint";
const HINT_LINE_CAP: usize = 1024;
const SUBMITTED_CAP: usize = 16;
const HINTED_CAP: usize = 100;
const IGNORED_CAP: u64 = 5;
const TRACKED_EVERY: Duration = Duration::from_secs(1);

const OFFICIAL: [&str; 14] = [
    "claude-code-marketplace",
    "claude-code-plugins",
    "claude-plugins-official",
    "anthropic-marketplace",
    "anthropic-plugins",
    "agent-skills",
    "anthropic-agent-skills",
    "life-sciences",
    "knowledge-work-plugins",
    "claude-for-legal",
    "claude-for-financial-services",
    "financial-services-plugins",
    "first-party-plugins",
    "claude-tag-plugins",
];

fn official(market: &str) -> bool {
    OFFICIAL.contains(&market.to_lowercase().as_str())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Hint {
    pub value: String,
    pub source_command: String,
}

#[derive(Default)]
struct HintStore {
    submitted: VecDeque<Hint>,
    shown_this_session: bool,
}

static HINTS: LazyLock<Mutex<HintStore>> = LazyLock::new(Mutex::default);

fn hints() -> std::sync::MutexGuard<'static, HintStore> {
    HINTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn hint_line(line: &str) -> bool {
    static HINT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"^[ \t]*<claude-code-hint(?:[ \t]+(?:v|type|value)=(?:"[\w.@:/-]*"|[\w.@:-]+)){0,3}[ \t]*/>[ \t]*$"#).expect("valid pattern")
    });
    if line.len() > HINT_LINE_CAP || !line.contains(HINT_PREFIX) {
        return false;
    }
    let after = line.trim_start_matches([' ', '\t']).get(HINT_PREFIX.len()..).and_then(|rest| rest.chars().next());
    matches!(after, Some(' ' | '\t')) && HINT.is_match(line)
}

fn attributes(tag: &str) -> HashMap<String, String> {
    static ATTRIBUTE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(\w+)=(?:"([^"]*)"|([^\s/>]+))"#).expect("valid pattern"));
    ATTRIBUTE
        .captures_iter(tag)
        .map(|caps| (caps[1].to_string(), caps.get(2).or(caps.get(3)).map_or(String::new(), |value| value.as_str().to_string())))
        .collect()
}

fn extract(text: &str, command: &str) -> (Vec<Hint>, String) {
    static PLUGIN_ID: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}@[A-Za-z0-9][A-Za-z0-9._-]{0,63}$").expect("valid pattern"));
    if !text.contains(HINT_PREFIX) {
        return (Vec::new(), text.to_string());
    }
    let source_command = command.split_whitespace().next().unwrap_or("").to_string();
    let mut found = Vec::new();
    let mut out = String::new();
    let mut kept_from = 0;
    let mut at = text.find(HINT_PREFIX);
    while let Some(start) = at {
        let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
        let line_end = text[start..].find('\n').map_or(text.len(), |index| start + index);
        let line = &text[line_start..line_end];
        let tag = line.trim();
        if hint_line(tag) && line.bytes().all(|byte| byte == b'\t' || byte == b'\r' || (b' '..=b'~').contains(&byte)) {
            out.push_str(&text[kept_from..line_start]);
            kept_from = if line.ends_with('\r') { line_end - 1 } else { line_end };
            let attrs = attributes(&tag[HINT_PREFIX.len() + 1..tag.len() - 2]);
            let value = attrs.get("value").cloned().unwrap_or_default();
            match (attrs.get("v").map(String::as_str), attrs.get("type").map(String::as_str)) {
                (Some("1"), Some("plugin")) if !value.is_empty() && PLUGIN_ID.is_match(&value) => {
                    found.push(Hint { value, source_command: source_command.clone() })
                }
                (v, kind) => crate::skills::debug_log_line(&format!(
                    "[claudeCodeHints] dropped hint (v={}, type={}, value={value:?})",
                    v.unwrap_or(""),
                    kind.unwrap_or("")
                )),
            }
        }
        at = text[line_end..].find(HINT_PREFIX).map(|index| line_end + index);
    }
    out.push_str(&text[kept_from..]);
    if out != text {
        static BLANKS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\n{3,}").expect("valid pattern"));
        out = BLANKS.replace_all(&out, "\n\n").into_owned();
    }
    (found, out)
}

pub(crate) fn take_hints(output: String, command: &str, main_thread: bool) -> String {
    if !output.contains(HINT_PREFIX) {
        return output;
    }
    let (found, stripped) = extract(&output, command);
    if main_thread {
        let mut store = hints();
        if !store.shown_this_session {
            for hint in found {
                if store.submitted.len() >= SUBMITTED_CAP {
                    store.submitted.pop_front();
                }
                store.submitted.push_back(hint);
            }
        }
    }
    stripped
}

fn hint_config() -> (Vec<String>, bool) {
    let root = crate::config::read_global_root();
    let hints = root.get("claudeCodeHints");
    let plugins = hints
        .and_then(|hints| hints.get("plugin"))
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let disabled = hints.and_then(|hints| hints.get("disabled")).and_then(Value::as_bool) == Some(true);
    (plugins, disabled)
}

fn split_id(id: &str) -> Option<(&str, &str)> {
    id.rsplit_once('@').filter(|(name, market)| !name.is_empty() && !market.is_empty())
}

fn display_name(entry: &Value) -> String {
    let field = |key: &str| entry.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()).map(str::to_string);
    field("displayName").or_else(|| field("name")).unwrap_or_else(|| "(unprintable plugin name)".to_string())
}

fn resolve_hint(hint: &Hint) -> Option<PluginOffer> {
    let (name, market) = split_id(&hint.value)?;
    let entry = crate::plugin_market::recommend_catalogs()
        .into_iter()
        .find(|catalog| catalog.name == market)
        .and_then(|catalog| catalog.plugins.into_iter().find(|plugin| plugin.get("name").and_then(Value::as_str) == Some(name)));
    crate::skills::debug_log_line(&format!(
        "tengu_plugin_hint_detected plugin_name={name} marketplace_name={market} result={}",
        if entry.is_some() { "passed" } else { "not_in_cache" }
    ));
    let Some(entry) = entry else {
        crate::skills::debug_log_line(&format!("[hintRecommendation] {} not found in marketplace cache", hint.value));
        return None;
    };
    Some(PluginOffer::new(
        hint.value.clone(),
        display_name(&entry),
        entry.get("description").and_then(Value::as_str).map(str::to_string),
        market.to_string(),
        hint.source_command.clone(),
    ))
}

fn lsp_servers(declared: &Value) -> Option<(HashSet<String>, String)> {
    let one = |servers: &Value| -> Option<(HashSet<String>, String)> {
        let mut extensions = HashSet::new();
        let mut command = None;
        for config in servers.as_object()?.values().filter(|config| config.is_object()) {
            if command.is_none() {
                command = config.get("command").and_then(Value::as_str).map(str::to_string);
            }
            if let Some(map) = config.get("extensionToLanguage").and_then(Value::as_object) {
                extensions.extend(map.keys().map(|key| key.to_lowercase()));
            }
        }
        (!extensions.is_empty()).then_some(()).and(command).map(|command| (extensions, command))
    };
    match declared {
        Value::Array(list) => list.iter().filter(|item| !item.is_string()).find_map(one),
        Value::Object(_) => one(declared),
        _ => None,
    }
}

fn lsp_disabled(root: &Value) -> bool {
    root.get("lspRecommendationDisabled") == Some(&Value::Bool(true))
        || root.get("lspRecommendationIgnoredCount").and_then(Value::as_u64).unwrap_or(0) >= IGNORED_CAP
}

fn binary_found(command: &str) -> bool {
    static FOUND: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(Mutex::default);
    static SAFE: LazyLock<regex::Regex> = LazyLock::new(|| {
        let pattern = if cfg!(windows) { r"^[A-Za-z0-9/\\][A-Za-z0-9_.+:\\?/-]*$" } else { r"^[A-Za-z0-9/][A-Za-z0-9_.+/-]*$" };
        regex::Regex::new(pattern).expect("valid pattern")
    });
    let command = command.trim();
    if command.is_empty() || !SAFE.is_match(command) {
        return false;
    }
    let mut cache = FOUND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache.entry(command.to_string()).or_insert_with(|| crate::terminal_io::which(command).is_some())
}

fn extension(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rfind('.') {
        Some(0) | None => String::new(),
        Some(index) => name[index..].to_lowercase(),
    }
}

fn lsp_matches(path: &str) -> Vec<PluginOffer> {
    let root = crate::config::read_global_root();
    if lsp_disabled(&root) {
        return Vec::new();
    }
    let ext = extension(path);
    if ext.is_empty() {
        return Vec::new();
    }
    let never: Vec<&str> = root.get("lspRecommendationNeverPlugins").and_then(Value::as_array).map(|list| list.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let mut found: Vec<(bool, PluginOffer)> = Vec::new();
    for catalog in crate::plugin_market::recommend_catalogs() {
        let directory = catalog.source.get("source").and_then(Value::as_str) == Some("pluginDirectory");
        if directory || !crate::plugin_market::recommend_source_allowed(&catalog.source) {
            continue;
        }
        for entry in &catalog.plugins {
            let Some(name) = entry.get("name").and_then(Value::as_str) else { continue };
            let Some((extensions, command)) = entry.get("lspServers").and_then(lsp_servers) else { continue };
            let id = format!("{name}@{}", catalog.name);
            if !extensions.contains(&ext)
                || never.contains(&id.as_str())
                || crate::plugin_market::recommend_blocked(&id)
                || crate::plugin_market::recommend_installed(&id)
                || !binary_found(&command)
            {
                continue;
            }
            let offer = PluginOffer::new(
                id,
                display_name(entry),
                entry.get("description").and_then(Value::as_str).map(str::to_string),
                catalog.name.clone(),
                ext.clone(),
            );
            found.push((official(&catalog.name), offer));
        }
    }
    found.sort_by_key(|(official, _)| !*official);
    found.into_iter().map(|(_, offer)| offer).collect()
}

fn lsp_lookup(files: &[String]) -> Option<(usize, PluginOffer)> {
    let mut missed = HashSet::new();
    for (index, file) in files.iter().enumerate() {
        let ext = extension(file);
        if missed.contains(&ext) {
            continue;
        }
        if let Some(offer) = lsp_matches(file).into_iter().next() {
            crate::skills::debug_log_line(&format!("[useLspPluginRecommendation] Found match: {} for {file}", offer.plugin_name));
            return Some((index, offer));
        }
        missed.insert(ext);
    }
    None
}

enum Job {
    Lsp(JoinHandle<Option<(usize, PluginOffer)>>, Vec<String>),
    Hint(JoinHandle<Option<PluginOffer>>, Hint),
    Asking(Option<(Vec<String>, usize)>),
}

pub(super) struct Install {
    name: String,
    key: &'static str,
    run: JoinHandle<Result<Option<String>, String>>,
}

#[derive(Default)]
pub(super) struct Recommend {
    job: Option<Job>,
    waiting: Vec<&'static str>,
    seen: HashSet<String>,
    tracked_at: Option<Instant>,
    lsp_shown: bool,
    hinted: HashSet<String>,
    pending: Option<Hint>,
    pub installs: Vec<Install>,
}

impl Recommend {
    fn want(&mut self, kind: &'static str) {
        if !self.waiting.contains(&kind) {
            self.waiting.push(kind);
        }
    }

    fn tracked(rt: &crate::tools::Runtime) -> Vec<String> {
        let Ok(guard) = rt.session.lock() else { return Vec::new() };
        let Some(session) = guard.as_ref() else { return Vec::new() };
        let (path, cwd, id) = (session.path.clone(), session.cwd.clone(), session.id.clone());
        drop(guard);
        crate::checkpoints::with_store(&path, &cwd, &id, |store| store.tracked.iter().cloned().collect())
    }

    fn offer_hint(&mut self, hint: Hint) {
        let (recorded, disabled) = hint_config();
        if hints().shown_this_session || disabled || recorded.len() >= HINTED_CAP {
            return;
        }
        let Some((_, market)) = split_id(&hint.value) else { return };
        if !official(market)
            || recorded.contains(&hint.value)
            || crate::plugin_market::recommend_installed(&hint.value)
            || crate::plugin_market::recommend_blocked(&hint.value)
            || !self.hinted.insert(hint.value.clone())
        {
            return;
        }
        self.pending = Some(hint);
        self.want("hint");
    }

    pub(super) fn service(&mut self, rt: &crate::tools::Runtime, busy: bool, now: Instant) -> Option<Ask> {
        let submitted: Vec<Hint> = hints().submitted.drain(..).collect();
        for hint in submitted {
            self.offer_hint(hint);
        }
        if self.tracked_at.is_none_or(|at| now.saturating_duration_since(at) >= TRACKED_EVERY) {
            self.tracked_at = Some(now);
            if !self.lsp_shown && Self::tracked(rt).iter().any(|file| !self.seen.contains(file)) {
                self.want("lsp");
            }
        }
        if self.job.is_none() && !self.waiting.is_empty() {
            let kind = self.waiting.remove(0);
            if busy {
                self.waiting.clear();
            } else {
                self.start(kind, rt);
            }
        }
        match self.job.take()? {
            Job::Lsp(run, files) if run.is_finished() => match run.join().ok().flatten() {
                Some((index, offer)) => {
                    self.job = Some(Job::Asking(Some((files, index))));
                    Some(Ask::LspRecommendation(offer))
                }
                None => None,
            },
            Job::Hint(run, hint) if run.is_finished() => {
                if self.pending.as_ref() == Some(&hint) {
                    self.pending = None;
                }
                let offer = run.join().ok().flatten()?;
                crate::skills::debug_log_line(&format!("[useClaudeCodeHintRecommendation] surfacing {} from {}", offer.plugin_id, offer.detail));
                self.job = Some(Job::Asking(None));
                Some(Ask::PluginHint(offer))
            }
            job => {
                // A lookup's wake can come before its thread ends: the loop
                // passes again until it has.
                if matches!(job, Job::Lsp(..) | Job::Hint(..)) {
                    crate::tui::pass_at(now + crate::tui::frame_clock::PASS);
                }
                self.job = Some(job);
                None
            }
        }
    }

    fn start(&mut self, kind: &'static str, rt: &crate::tools::Runtime) {
        match kind {
            "lsp" => {
                if self.lsp_shown {
                    return;
                }
                let fresh: Vec<String> = Self::tracked(rt).into_iter().filter(|file| self.seen.insert(file.clone())).collect();
                if fresh.is_empty() {
                    return;
                }
                let files = fresh.clone();
                self.job = Some(Job::Lsp(std::thread::spawn(move || woken(lsp_lookup(&files))), fresh));
            }
            _ => {
                let Some(hint) = self.pending.clone() else { return };
                if hints().shown_this_session {
                    self.pending = None;
                    return;
                }
                let lookup = hint.clone();
                self.job = Some(Job::Hint(std::thread::spawn(move || woken(resolve_hint(&lookup))), hint));
            }
        }
    }

    pub(super) fn lsp_answered(&mut self, offer: &PluginOffer, result: &str) -> Option<Install> {
        let asked = match self.job.take() {
            Some(Job::Asking(asked)) => asked,
            other => {
                self.job = other;
                None
            }
        };
        if result == "cancelled" {
            if let Some((files, index)) = asked {
                for file in &files[index..] {
                    self.seen.remove(file);
                }
            }
            return None;
        }
        self.lsp_shown = true;
        crate::skills::debug_log_line(&format!("[useLspPluginRecommendation] User response: {result} for {}", offer.plugin_name));
        let update = |change: &dyn Fn(&mut Value)| {
            let _ = crate::config::transact_global(|root| {
                change(root);
                Ok(())
            });
        };
        match result {
            "yes" => return Some(install(offer, "lsp-plugin")),
            "timeout" => update(&|root| {
                let count = root.get("lspRecommendationIgnoredCount").and_then(Value::as_u64).unwrap_or(0) + 1;
                root["lspRecommendationIgnoredCount"] = Value::from(count);
            }),
            "never" => update(&|root| {
                let mut list = root.get("lspRecommendationNeverPlugins").and_then(Value::as_array).cloned().unwrap_or_default();
                if !list.iter().any(|id| id.as_str() == Some(&offer.plugin_id)) {
                    list.push(Value::String(offer.plugin_id.clone()));
                }
                root["lspRecommendationNeverPlugins"] = Value::Array(list);
            }),
            "disable" => update(&|root| {
                root["lspRecommendationDisabled"] = Value::Bool(true);
            }),
            _ => {}
        }
        None
    }

    pub(super) fn hint_answered(&mut self, offer: &PluginOffer, result: &str) -> Option<Install> {
        if matches!(self.job, Some(Job::Asking(_))) {
            self.job = None;
        }
        if result == "cancelled" {
            return None;
        }
        hints().shown_this_session = true;
        let _ = crate::config::transact_global(|root| {
            if !root.get("claudeCodeHints").is_some_and(Value::is_object) {
                root["claudeCodeHints"] = serde_json::json!({});
            }
            let hints = &mut root["claudeCodeHints"];
            let mut list = hints.get("plugin").and_then(Value::as_array).cloned().unwrap_or_default();
            if !list.iter().any(|id| id.as_str() == Some(&offer.plugin_id)) {
                list.push(Value::String(offer.plugin_id.clone()));
            }
            hints["plugin"] = Value::Array(list);
            if result == "disable" {
                hints["disabled"] = Value::Bool(true);
            }
            Ok(())
        });
        crate::skills::debug_log_line(&format!(
            "tengu_plugin_hint_response plugin_name={} marketplace_name={} response={result}",
            split_id(&offer.plugin_id).map_or("", |(name, _)| name),
            offer.marketplace
        ));
        (result == "yes").then(|| install(offer, "hint-plugin"))
    }

    pub(super) fn reap_installs(&mut self) -> Vec<Notification> {
        let mut notes = Vec::new();
        let mut index = 0;
        while index < self.installs.len() {
            if !self.installs[index].run.is_finished() {
                index += 1;
                continue;
            }
            let Install { name, key, run } = self.installs.remove(index);
            let outcome = run.join().unwrap_or_else(|_| Err(String::new()));
            notes.push(install_notice(&name, key, outcome));
        }
        if !self.installs.is_empty() {
            // An install's wake can come before its thread ends: the loop
            // passes again until it has.
            crate::tui::pass_at(Instant::now() + crate::tui::frame_clock::PASS);
        }
        notes
    }

    #[cfg(test)]
    fn fresh_hint(&mut self, hint: Hint) {
        self.pending = Some(hint);
        self.want("hint");
    }
}

fn install(offer: &PluginOffer, key: &'static str) -> Install {
    let id = offer.plugin_id.clone();
    Install {
        name: if offer.plugin_name.trim().is_empty() { "(unnamed plugin)".to_string() } else { offer.plugin_name.clone() },
        key,
        run: std::thread::spawn(move || {
            let outcome = crate::plugin_market::panel_install(&id, "user").map(|_| crate::plugin_market::grants::notice(&id));
            woken(outcome)
        }),
    }
}

fn woken<T>(answer: T) -> T {
    crate::tui::wake();
    answer
}

fn install_notice(name: &str, key: &str, outcome: Result<Option<String>, String>) -> Notification {
    match outcome {
        Ok(grants) => {
            crate::skills::debug_log_line("plugin_recommendation_install");
            let mut text = format!("\u{2714} {name} installed \u{b7} restart to apply");
            if let Some(notice) = grants {
                text.push('\n');
                text.push_str(&notice);
            }
            Notification::text(format!("{key}-installed"), text, Some(Tone::Success), Priority::Immediate).timeout(Duration::from_secs(5))
        }
        Err(message) if message.contains("blocked by your organization's policy") => Notification::text(
            format!("{key}-install-refused"),
            format!("{name} is blocked by your organization's policy and can't be installed"),
            Some(Tone::Warning),
            Priority::Immediate,
        )
        .timeout(Duration::from_secs(8)),
        Err(message) => {
            crate::skills::debug_log_at("ERROR", &format!("Failed to install plugin {name}: {message}"));
            Notification::text(format!("{key}-install-failed"), format!("couldn't install {name}"), Some(Tone::Error), Priority::Immediate)
                .timeout(Duration::from_secs(5))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_lines_leave_the_output_and_valid_plugin_hints_are_kept() {
        let text = "start\n<claude-code-hint v=\"1\" type=\"plugin\" value=\"lint@claude-plugins-official\" />\n\n\nend";
        let (found, stripped) = extract(text, "  mytool --fix x");
        assert_eq!(found, [Hint { value: "lint@claude-plugins-official".into(), source_command: "mytool".into() }]);
        assert_eq!(stripped, "start\n\nend");
        let (found, stripped) = extract("<claude-code-hint v=2 type=plugin value=a@b />\nok", "x");
        assert!(found.is_empty());
        assert_eq!(stripped, "\nok");
        let (found, _) = extract("<claude-code-hint v=1 type=plugin value=not-an-id />", "x");
        assert!(found.is_empty());
        let (found, stripped) = extract("say <claude-code-hint v=1 type=plugin value=a@b />", "x");
        assert!(found.is_empty());
        assert_eq!(stripped, "say <claude-code-hint v=1 type=plugin value=a@b />");
        assert_eq!(take_hints("plain".into(), "x", true), "plain");
    }

    #[test]
    fn lsp_declarations_name_their_extensions_and_command() {
        let declared = serde_json::json!({"rust": {"command": "rust-analyzer", "extensionToLanguage": {".RS": "rust"}}});
        let (extensions, command) = lsp_servers(&declared).unwrap();
        assert!(extensions.contains(".rs"));
        assert_eq!(command, "rust-analyzer");
        assert!(lsp_servers(&serde_json::json!("./lsp.json")).is_none());
        assert!(lsp_servers(&serde_json::json!(["./lsp.json", declared])).is_some());
        assert!(lsp_servers(&serde_json::json!({"x": {"command": "x"}})).is_none());
        assert_eq!(extension("src/main.RS"), ".rs");
        assert_eq!(extension(".bashrc"), "");
        assert_eq!(extension("Makefile"), "");
        assert!(lsp_disabled(&serde_json::json!({"lspRecommendationIgnoredCount": 5})));
        assert!(!lsp_disabled(&serde_json::json!({"lspRecommendationIgnoredCount": 4})));
    }

    #[test]
    fn only_official_marketplaces_may_be_hinted() {
        assert!(official("Claude-Plugins-Official"));
        assert!(!official("someone-else"));
        assert_eq!(split_id("a@b@c"), Some(("a@b", "c")));
        assert_eq!(split_id("@b"), None);
    }

    #[test]
    fn a_cancelled_lsp_recommendation_leaves_its_files_to_be_looked_at_again() {
        let mut recommend = Recommend::default();
        let files: Vec<String> = ["a.rs", "b.py", "c.go"].iter().map(|file| file.to_string()).collect();
        recommend.seen.extend(files.iter().cloned());
        recommend.job = Some(Job::Asking(Some((files, 1))));
        let offer = PluginOffer::new("p@m".into(), "p".into(), None, "m".into(), ".py".into());
        assert!(recommend.lsp_answered(&offer, "cancelled").is_none());
        assert!(recommend.seen.contains("a.rs"));
        assert!(!recommend.seen.contains("b.py") && !recommend.seen.contains("c.go"));
        assert!(!recommend.lsp_shown);
        recommend.fresh_hint(Hint { value: "x@claude-plugins-official".into(), source_command: "x".into() });
        assert_eq!(recommend.waiting, ["hint"]);
    }

    #[test]
    fn install_outcomes_become_the_reference_notices() {
        assert_eq!(install_notice("lint", "hint-plugin", Ok(None)).plain(), "\u{2714} lint installed \u{b7} restart to apply");
        let notice = install_notice("lint", "lsp-plugin", Ok(Some("lint: PreToolUse hook, every call (can approve or rewrite)".into())));
        assert!(notice.plain().contains("PreToolUse hook, every call (can approve or rewrite)"));
        let refused = install_notice("lint", "lsp-plugin", Err("Plugin \"lint@m\" is blocked by your organization's policy and cannot be installed".into()));
        assert_eq!(refused.key, "lsp-plugin-install-refused");
        assert_eq!(refused.plain(), "lint is blocked by your organization's policy and can't be installed");
        assert_eq!(install_notice("lint", "lsp-plugin", Err("network".into())).plain(), "couldn't install lint");
    }
}
