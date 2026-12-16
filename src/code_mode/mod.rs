pub mod bridge;
mod edit_note;
pub mod notes;
pub mod inspect_natives;
pub mod precheck;
mod print;
pub mod prelude;
pub mod prompt;
pub mod realm;
pub mod realm_child;
pub mod resume;
pub mod startup;
mod search;
mod stop_report;
pub mod state;
pub mod text;
pub mod tool;
pub mod transform;
mod transform_nested;

#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU8, Ordering};

pub use startup::{restart_blocker, signed_in_as_when_kept, answer_dialog, close_after_setup, confirm_headless, review_in_setup, settle, withdraw_once_model_known, Launch, Step};
pub use state::{dialog_open, Settled};

pub fn engine_ready() -> bool {
    realm::self_check()
}

pub fn enabled() -> bool {
    active()
}

pub fn active() -> bool {
    state::with(|core| core.pinned_off.is_none()) && active_unpinned()
}

pub(crate) fn active_unpinned() -> bool {
    state::accepted() && engine_ready()
}

pub fn accepted() -> bool {
    state::accepted()
}

pub fn refusal(reason: &str) -> String {
    text::notice(reason, startup::desktop_host(), state::marked_by_code_tab())
}

pub fn banner() -> Option<String> {
    match state::settled() {
        Settled::On { .. } if state::with(|core| core.pinned_off.is_none()) => Some(format!("{} is on", text::TITLE)),
        Settled::Refused(why) => Some(refusal(&why)),
        _ => None,
    }
}

pub fn status_row() -> Option<(String, String)> {
    let value = text::status_value(&state::settled(), active(), startup::desktop_host(), state::marked_by_code_tab())?;
    Some((text::NAME.to_string(), value))
}

pub const TOOL_LABEL: &str = "Code";

pub use startup::veto_message;

pub fn asked_in_flag() -> bool {
    state::with(|core| core.kept.asked_in) == Some("flagSettings")
}

pub fn note_model(model: &str) {
    state::with(|core| core.model = Some(model.to_string()));
}

const NAMES_ONLY: [&str; 18] = [
    "CronCreate", "CronDelete", "CronList", "Edit", "EnterPlanMode", "EnterWorktree", "ExitPlanMode", "ExitWorktree", "Monitor", "RemoteTrigger",
    "SendMessage", "TaskStop", "WebFetch", "WebSearch", "Write", "Glob", "Grep", "NotebookEdit",
];

fn interface_tools(pool: &[&crate::api::ToolDef], enabled: &[String], long_lane: bool) -> Vec<prompt::ToolDecl> {
    let registry: std::collections::HashSet<String> = crate::tools::deferred_defs().into_iter()
        .chain(crate::tools::search_fallback_defs())
        .map(|def| def.name)
        .chain(pool.iter().map(|def| def.name.clone()))
        .collect();
    let skipped = |name: &str| matches!(name, "ToolSearch" | "DeferredToolPlaceholder") || NAMES_ONLY.contains(&name);
    let mut declared: Vec<&&crate::api::ToolDef> = pool.iter()
        .filter(|def| !matches!(def.name.as_str(), "Read" | "Bash" | "Glob" | "Grep") && !def.defer_loading && !(skipped(&def.name) && !matches!(def.name.as_str(), "Glob" | "Grep")))
        .collect();
    declared.sort_by(|a, b| a.name.cmp(&b.name));
    let mut out: Vec<prompt::ToolDecl> = declared.into_iter().map(|def| {
        let doc = (def.name == "Workflow").then(|| {
            let body = &def.description;
            let from = body.find("ONLY call this tool").unwrap_or(0);
            let to = body.find("Every script must begin").unwrap_or(body.len());
            let guideline = ["This session has the default workflow size guideline", "A workflow size guideline is configured"]
                .iter().find_map(|mark| body.find(mark)).map(|at| body[at..].trim_end());
            let mut text = format!("\n{}: {}", def.name, body[from..to.max(from)].trim_end());
            if let Some(guideline) = guideline { text.push_str("\n"); text.push_str(guideline); }
            let mut folded = String::new();
            let mut newline = false;
            for ch in text.chars() {
                if ch == '\n' { newline = true; continue; }
                if newline { folded.push_str("\n   * "); newline = false; }
                folded.push(ch);
            }
            if newline { folded.push_str("\n   * "); }
            folded
        });
        let doc = doc.or_else(|| (def.name == "Artifact").then(|| artifact_doc(&def.input_schema, pool)));
        let doc = doc.or_else(|| (def.name == "PowerShell").then(|| format!("In PowerShell code: {POWERSHELL_ALIASES}")));
        prompt::ToolDecl { name: def.name.clone(), schema: Some(def.input_schema.clone()), doc }
    }).collect();
    // The file reader and the shell close the declared tools; without a shell the
    // search tools stand in for it, declared with their schemas.
    let mut closing: Vec<&str> = Vec::new();
    for name in ["Read", "Bash", "Glob", "Grep"] {
        if let Some(def) = pool.iter().find(|def| def.name == name) {
            closing.push(name);
            let doc = (name == "Bash" && cfg!(windows)).then(|| GIT_BASH.to_string());
            let mut schema = def.input_schema.clone();
            if name == "Bash" && !long_lane {
                if let Some(properties) = schema.get_mut("properties").and_then(serde_json::Value::as_object_mut) {
                    properties.remove("run_in_background");
                }
            }
            out.push(prompt::ToolDecl { name: def.name.clone(), schema: Some(schema), doc });
        }
    }
    let has_shell = pool.iter().any(|def| def.name == "Bash");
    for name in NAMES_ONLY {
        if closing.contains(&name) || (name == "Monitor" && !has_shell) { continue; }
        // The interactive pool can enable plan tools without loading their schemas.
        let available = match name {
            "EnterPlanMode" | "ExitPlanMode" => enabled.iter().any(|tool| tool == name),
            "Glob" | "Grep" => true,
            _ => registry.contains(name),
        };
        if available {
            out.push(prompt::ToolDecl { name: name.to_string(), schema: None, doc: None });
        }
    }
    out
}

const POWERSHELL_ALIASES: &str = "Give helper functions a new Verb-Noun name such as Read-Doc, also in script files. A built-in alias (rd, rm, del, ri, sc, mv and others) runs instead of a function with the same name, with no warning.";
const GIT_BASH: &str = "Runs Git Bash, and so does $. Use Unix shell syntax, not PowerShell's or cmd.exe's.";

const ARTIFACT_READ_FIRST: &str = "**Files Claude did not write**: Claude reads the whole file before publishing it, even when the person asks it not to. Publishing distributes the content, and Claude never distributes what it has not seen. A request for privacy is a reason to read before publishing, not an exemption. If Claude cannot read the file, it does not publish it.";
const ARTIFACT_NEVER_PUBLISHES: &str = "**Claude never publishes** a page that impersonates a real person or organization, for example by using their name, branding, byline or domain. Claude also never publishes fabricated records, receipts or reviews presented as genuine, forms or flows that collect credentials or payment details under false pretenses, or content that targets a private individual. Claude refuses whether it wrote the page or the person supplied it, and whatever purpose is claimed, such as a prop or a test, when the page would work as the real thing. If publishing is refused, Claude does not suggest other ways to host or share the page.";

fn artifact_doc(schema: &serde_json::Value, pool: &[&crate::api::ToolDef]) -> String {
    let skill = pool.iter().any(|def| def.name == "Skill");
    let edits = schema.get("properties").and_then(serde_json::Value::as_object).is_some_and(|properties| properties.contains_key("edits"));
    let tail = format!(
        "{}To change an artifact that this conversation didn't publish, read it in this conversation first, or the publish is refused. Build on what comes back, and publish from a later script with its link as `url`: without `url`, that publish creates a separate artifact. To change a page that you published in this conversation, publish the same `file_path` again with no `url`{}.",
        if skill { "Before writing a new page, load the `artifact-design` skill and read it. " } else { "" },
        if edits { ", and a small change as `edits`" } else { "" },
    );
    ["", ARTIFACT_READ_FIRST, ARTIFACT_NEVER_PUBLISHES, &tail].join("\n   * ")
}

#[cfg(test)]
mod artifact_doc_tests {
    use super::*;

    fn def(name: &str, schema: serde_json::Value) -> crate::api::ToolDef {
        crate::api::ToolDef { name: name.into(), description: String::new(), input_schema: schema, defer_loading: false }
    }

    #[test]
    fn artifact_entry_tells_claude_to_read_and_update_in_place() {
        let artifact = def("Artifact", serde_json::json!({"type":"object","properties":{"action":{"type":"string"},"edits":{"type":"array"}}}));
        let skill = def("Skill", serde_json::json!({"type":"object","properties":{}}));
        let tools = interface_tools(&[&artifact, &skill], &[], false);
        let doc = tools.iter().find(|tool| tool.name == "Artifact").and_then(|tool| tool.doc.clone()).unwrap();
        assert!(doc.starts_with("\n   * **Files Claude did not write**: Claude reads the whole file before publishing it"));
        assert!(doc.contains(".\n   * **Claude never publishes** a page"));
        assert!(doc.ends_with("\n   * Before writing a new page, load the `artifact-design` skill and read it. To change an artifact that this conversation didn't publish, read it in this conversation first, or the publish is refused. Build on what comes back, and publish from a later script with its link as `url`: without `url`, that publish creates a separate artifact. To change a page that you published in this conversation, publish the same `file_path` again with no `url`, and a small change as `edits`."));
        let bare = def("Artifact", serde_json::json!({"type":"object","properties":{"action":{"type":"string"}}}));
        let doc = interface_tools(&[&bare], &[], false).into_iter().find(|tool| tool.name == "Artifact").and_then(|tool| tool.doc).unwrap();
        assert!(doc.ends_with("\n   * To change an artifact that this conversation didn't publish, read it in this conversation first, or the publish is refused. Build on what comes back, and publish from a later script with its link as `url`: without `url`, that publish creates a separate artifact. To change a page that you published in this conversation, publish the same `file_path` again with no `url`."));
        assert!(interface_tools(&[&skill], &[], false).iter().all(|tool| tool.doc.is_none()));
    }

    #[test]
    fn repl_declarations_keep_plan_selection_and_shell_options_session_local() {
        let bash = def("Bash", serde_json::json!({"properties":{
            "command":{"type":"string"}, "run_in_background":{"type":"boolean"}, "timeout":{"type":"number"}
        }}));
        let exit = def("ExitPlanMode", serde_json::json!({}));
        let interactive = interface_tools(&[&bash, &exit], &["EnterPlanMode".into()], false);
        let plans: Vec<_> = interactive.iter().filter(|tool| tool.name.ends_with("PlanMode")).collect();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].name, "EnterPlanMode");
        assert!(plans[0].schema.is_none());
        let shell = interactive.iter().find(|tool| tool.name == "Bash").unwrap();
        let properties = &shell.schema.as_ref().unwrap()["properties"];
        assert!(properties.get("run_in_background").is_none());
        assert_eq!(properties["timeout"]["type"], "number");

        let print = interface_tools(&[&bash], &[], true);
        assert!(!print.iter().any(|tool| tool.name.ends_with("PlanMode")));
        let shell = print.iter().find(|tool| tool.name == "Bash").unwrap();
        assert_eq!(shell.schema.as_ref().unwrap()["properties"]["run_in_background"]["type"], "boolean");
    }

    #[test]
    fn script_deadline_and_exposed_shell_schema_follow_the_session() {
        use sha2::Digest;
        let defs: Vec<crate::api::ToolDef> = serde_json::from_str(crate::bundled_assets::REAL_TOOLS).unwrap();
        let bash = defs.iter().find(|def| def.name == "Bash").unwrap();
        for (print, schema) in [
            (true, "0ade9e8dd6fdf5f78db480c403920c21bd06796b3b79e982a3937f69258a941f"),
            (false, "85f238f3a291499154e6f0e02ac0c737a77be9827c95d109d74045f019fd8575"),
        ] {
            let text = prompt::full_prompt(&prompt::PromptInputs {
                tools: interface_tools(&[bash], &["EnterPlanMode".into(), "ExitPlanMode".into()], print),
                long_lane: print,
                background_deadline: print,
                async_gate: !print,
                poll_tool_present: !print,
                ..Default::default()
            });
            let fields = text.split_once("  Bash(input:").unwrap().1.split_once("  // Also callable").unwrap().0;
            assert_eq!(format!("{:x}", sha2::Sha256::digest(fields.as_bytes())), schema);
            if print {
                assert!(text.contains("A script is stopped 7200000 ms after it starts, not counting the time spent waiting on permission prompts, and a command still running then is stopped too and its output is lost."));
                assert!(text.contains("`timeout` is how long the job may run (600000 ms if you give none, at most 7200000 ms)."));
            } else {
                assert!(text.contains("The script is stopped 600000 ms after it starts, not counting time spent waiting at permission prompts.\n"));
                assert!(text.contains("EnterPlanMode, EnterWorktree, ExitPlanMode, ExitWorktree"));
            }
        }
    }

    #[test]
    fn shell_entries_say_how_their_code_runs() {
        let object = serde_json::json!({"type":"object","properties":{}});
        let (bash, powershell) = (def("Bash", object.clone()), def("PowerShell", object));
        let tools = interface_tools(&[&bash, &powershell], &[], false);
        let doc = |name: &str| tools.iter().find(|tool| tool.name == name).and_then(|tool| tool.doc.clone());
        assert_eq!(doc("PowerShell").as_deref(), Some("In PowerShell code: Give helper functions a new Verb-Noun name such as Read-Doc, also in script files. A built-in alias (rd, rm, del, ri, sc, mv and others) runs instead of a function with the same name, with no warning."));
        assert_eq!(doc("Bash").as_deref(), cfg!(windows).then_some("Runs Git Bash, and so does $. Use Unix shell syntax, not PowerShell's or cmd.exe's."));
    }
}

pub fn declare(defs: &mut Vec<crate::api::ToolDef>, mode: &str, enabled: &[String]) {
    let detached = matches!(mode, "auto" | "bypassPermissions");
    let inner: Vec<&crate::api::ToolDef> = defs.iter()
        .filter(|def| !matches!(def.name.as_str(), "REPL" | "Eval" | "Poll"))
        .collect();
    let unavailable_globals = Vec::new();
    let git_text = |description: &str| description.find("# Git\n").map(|at| description[at..].trim_end().to_string());
    let trailing_section = inner.iter()
        .find(|def| def.name == "Bash")
        .and_then(|def| git_text(&def.description))
        // A session without a shell still gets the guidance: it is the registry's, not Bash's.
        .or_else(|| crate::tools::real_defs(&crate::agent::default_model(), mode, true).iter()
            .find(|def| def.name == "Bash").and_then(|def| git_text(&def.description)))
        .unwrap_or_default();
    let long_lane = !crate::transcript::interactive();
    let (background_default_ms, background_max_ms) = crate::tools::background_bounds(long_lane);
    let inputs = prompt::PromptInputs {
        trailing_section,
        async_gate: detached,
        poll_tool_present: detached,
        tools: interface_tools(&inner, enabled, long_lane),
        unavailable_globals,
        long_lane,
        background_tasks_disabled: crate::tools::background_tasks_disabled(),
        background_deadline: crate::tools::background_deadline() && crate::flags::on("tengu_cosmic_shore"),
        background_default_ms,
        background_max_ms,
        mcp_throws: true,
        ..Default::default()
    };
    defs.retain(|def| !matches!(def.name.as_str(), "REPL" | "Eval" | "Poll"));
    defs.push(tool::definition(prompt::full_prompt(&inputs)));
    if detached {
        defs.push(tool::poll_definition());
    }
}

/// Whether a reply's prompt snapshot is filed ahead of the reply's own rows.
/// With Code Mode on, the reference files a REPL call's rows (its assistant
/// tool_use and the result) as script rows, after the snapshot its query loop
/// yields once the call has run, so in the transcript the snapshot leads the
/// assistant row. Other replies leave it to the next request, after their
/// results.
pub(crate) fn snapshot_leads_reply(tool_uses: &[(String, String, serde_json::Value)]) -> bool {
    enabled() && calls_script(tool_uses)
}

fn calls_script(tool_uses: &[(String, String, serde_json::Value)]) -> bool {
    tool_uses.iter().any(|(_, name, _)| matches!(name.as_str(), tool::NAME | tool::ALIAS))
}

#[cfg(test)]
mod snapshot_order_tests {
    use super::*;

    fn call(name: &str) -> (String, String, serde_json::Value) {
        ("toolu_1".to_string(), name.to_string(), serde_json::json!({}))
    }

    #[test]
    fn only_a_script_call_files_its_snapshot_first() {
        assert!(calls_script(&[call("REPL")]));
        assert!(calls_script(&[call("Eval")]));
        assert!(calls_script(&[call("Poll"), call("REPL")]));
        assert!(!calls_script(&[call("Bash"), call("Read")]));
        assert!(!calls_script(&[]));
    }

    #[test]
    fn code_mode_off_keeps_the_snapshot_after_the_results() {
        let _guard = state::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        state::reset();
        assert!(!snapshot_leads_reply(&[call("REPL")]));
    }
}

static INNER_CALLS: std::sync::Mutex<Option<std::collections::HashMap<String, Vec<serde_json::Value>>>> = std::sync::Mutex::new(None);

pub(crate) fn keep_inner_calls(outer_id: &str, calls: Vec<serde_json::Value>) {
    if calls.is_empty() { return; }
    INNER_CALLS.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(Default::default).insert(outer_id.to_string(), calls);
}

pub fn take_inner_calls(outer_id: &str) -> Vec<serde_json::Value> {
    INNER_CALLS.lock().unwrap_or_else(|error| error.into_inner()).as_mut().and_then(|map| map.remove(outer_id)).unwrap_or_default()
}

static RUNNING_INNER: std::sync::Mutex<Option<std::collections::HashSet<String>>> = std::sync::Mutex::new(None);

pub(crate) fn inner_call_running(id: &str, running: bool) {
    let mut guard = RUNNING_INNER.lock().unwrap_or_else(|error| error.into_inner());
    let set = guard.get_or_insert_with(Default::default);
    if running { set.insert(id.to_string()); } else { set.remove(id); }
    drop(guard);
    if !running {
        live_call_answered(id);
    }
}

pub fn is_inner_call(id: &str) -> bool {
    RUNNING_INNER.lock().unwrap_or_else(|error| error.into_inner()).as_ref().is_some_and(|set| set.contains(id))
}

#[derive(Debug, Clone)]
pub struct LiveCall {
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
    pub executing: bool,
    pub started: std::time::Instant,
    pub finished: bool,
}

struct LiveEntry {
    id: String,
    name: String,
    input: serde_json::Value,
    executing: std::sync::Arc<CallStart>,
    started: std::time::Instant,
    finished: bool,
    ended: bool,
}

impl LiveEntry {
    fn call(&self) -> LiveCall {
        LiveCall {
            id: self.id.clone(),
            name: self.name.clone(),
            input: self.input.clone(),
            executing: self.executing.started(),
            started: self.started,
            finished: self.finished,
        }
    }
}

static LIVE_CALLS: std::sync::Mutex<Option<std::collections::HashMap<String, Vec<LiveEntry>>>> = std::sync::Mutex::new(None);

pub(crate) fn live_call_started(outer_id: &str, id: &str, name: &str, input: &serde_json::Value, executing: std::sync::Arc<CallStart>) {
    let mut guard = LIVE_CALLS.lock().unwrap_or_else(|error| error.into_inner());
    guard.get_or_insert_with(Default::default).entry(outer_id.to_string()).or_default().push(LiveEntry {
        id: id.to_string(),
        name: name.to_string(),
        input: input.clone(),
        executing,
        started: std::time::Instant::now(),
        finished: false,
        ended: false,
    });
}

fn live_call_answered(id: &str) {
    let mut guard = LIVE_CALLS.lock().unwrap_or_else(|error| error.into_inner());
    let Some(map) = guard.as_mut() else { return };
    if let Some(entry) = map.values_mut().flatten().find(|entry| entry.id == id) {
        entry.finished = true;
    }
}

pub(crate) fn live_call_ended(outer_id: &str, id: &str) {
    let mut guard = LIVE_CALLS.lock().unwrap_or_else(|error| error.into_inner());
    let Some(calls) = guard.as_mut().and_then(|map| map.get_mut(outer_id)) else { return };
    if let Some(entry) = calls.iter_mut().find(|entry| entry.id == id) {
        entry.ended = true;
    }
}

pub fn live_calls(outer_id: &str) -> Vec<LiveCall> {
    LIVE_CALLS.lock().unwrap_or_else(|error| error.into_inner()).as_ref()
        .and_then(|map| map.get(outer_id))
        .map(|calls| calls.iter().filter(|entry| !entry.ended).map(LiveEntry::call).collect())
        .unwrap_or_default()
}

pub fn script_calls(outer_id: &str) -> Vec<LiveCall> {
    LIVE_CALLS.lock().unwrap_or_else(|error| error.into_inner()).as_ref()
        .and_then(|map| map.get(outer_id))
        .map(|calls| calls.iter().map(LiveEntry::call).collect())
        .unwrap_or_default()
}

pub fn take_script_calls(outer_id: &str) -> Vec<LiveCall> {
    LIVE_CALLS.lock().unwrap_or_else(|error| error.into_inner()).as_mut()
        .and_then(|map| map.remove(outer_id))
        .map(|calls| calls.iter().map(LiveEntry::call).collect())
        .unwrap_or_default()
}

tokio::task_local! {
    pub(crate) static INNER_READ: std::sync::Arc<std::sync::Mutex<Option<String>>>;
    pub(crate) static INNER_START: std::sync::Arc<CallStart>;
    pub(crate) static INNER_HOOK_STOP: std::sync::Arc<std::sync::Mutex<Option<(String, String, String)>>>;
}

pub(crate) const HOOK_STOPPED: &str = "This tool call did not run. A hook returned continue: false for another tool call from the same piece of code, so every further tool call from it is refused. The hook's reason is sent with that code's result.";

pub(crate) fn inner_call_hook_stopped(name: &str, id: &str, reason: &str) {
    let _ = INNER_HOOK_STOP.try_with(|slot| {
        slot.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(|| (name.to_string(), id.to_string(), reason.to_string()));
    });
}

pub(crate) fn hook_stopped_another_call(id: &str) -> bool {
    INNER_HOOK_STOP.try_with(|slot| slot.lock().unwrap_or_else(|error| error.into_inner()).as_ref().is_some_and(|(_, by, _)| by != id)).unwrap_or(false)
}

/// Whether a script's tool call has started. It is settled once, by whichever
/// comes first: the call passing its checks and starting, or the script that
/// made it returning, which closes it so the call can no longer start.
#[derive(Debug, Default)]
pub(crate) struct CallStart {
    state: AtomicU8,
    /// Set once the script's end has looked at the call.
    #[cfg(test)]
    looked: AtomicBool,
}

impl CallStart {
    const WAITING: u8 = 0;
    const STARTED: u8 = 1;
    const CLOSED: u8 = 2;

    #[cfg(test)]
    pub(crate) fn started_now() -> Self {
        Self { state: AtomicU8::new(Self::STARTED), ..Self::default() }
    }

    /// Starts the call unless the script has closed it first.
    pub(crate) fn start(&self) -> bool {
        self.state.compare_exchange(Self::WAITING, Self::STARTED, Ordering::SeqCst, Ordering::SeqCst)
            .map_or_else(|now| now == Self::STARTED, |_| true)
    }

    /// Closes the call unless it has started first; true when it did not start.
    pub(crate) fn close(&self) -> bool {
        #[cfg(test)]
        self.looked.store(true, Ordering::SeqCst);
        self.state.compare_exchange(Self::WAITING, Self::CLOSED, Ordering::SeqCst, Ordering::SeqCst)
            .map_or_else(|now| now == Self::CLOSED, |_| true)
    }

    pub(crate) fn started(&self) -> bool {
        self.state.load(Ordering::SeqCst) == Self::STARTED
    }
}

#[cfg(test)]
tokio::task_local! {
    /// A check that finishes on a later poll and then runs on for this long
    /// within it, before the call would start. A call that starts then waits
    /// (up to two seconds) for the script's end to look at it, so it is
    /// still under way when the script ends.
    pub(crate) static CHECKS_DELAY: std::time::Duration;
}

/// The point where a script's tool call, its checks passed, would start.
/// A call whose script has already returned is refused here.
pub(crate) async fn inner_call_starts() -> Result<(), &'static str> {
    #[cfg(test)]
    let delay = CHECKS_DELAY.try_with(|delay| *delay).ok();
    #[cfg(test)]
    if let Some(delay) = delay {
        tokio::task::yield_now().await;
        std::thread::sleep(delay);
    }
    let start = INNER_START.try_with(std::sync::Arc::clone).ok();
    if start.as_ref().is_some_and(|start| !start.start()) {
        return Err(bridge::NOT_STARTED);
    }
    #[cfg(test)]
    if let (Some(_), Some(start)) = (delay, &start) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !start.looked.load(Ordering::SeqCst) && std::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }
    Ok(())
}

pub(crate) fn defer_image_check(path: &str) -> bool {
    INNER_READ.try_with(|slot| *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(path.to_string())).is_ok()
}
