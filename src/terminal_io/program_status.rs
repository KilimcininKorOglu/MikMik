use base64::Engine;

const PROGRAM_STATUS: &str = "7501";
const TITLE_BYTES: usize = 192;
const MSG_BYTES: usize = 2048;
const ID_CHARS: usize = 32;
pub const MAX_CHILDREN: usize = 32;

pub const RESET: &str = "\x1b]7501;state=clear\x07";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Working,
    Blocked,
    Done,
    Idle,
    Error,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            State::Working => "working",
            State::Blocked => "blocked",
            State::Done => "done",
            State::Idle => "idle",
            State::Error => "error",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub state: State,
    pub id: Option<String>,
    pub kind: Option<&'static str>,
    pub progress: Option<f64>,
    pub title: Option<String>,
    pub msg: Option<String>,
}

impl Status {
    pub fn new(state: State) -> Status {
        Status { state, id: None, kind: None, progress: None, title: None, msg: None }
    }
}

fn cut(text: &str, bytes: usize) -> &str {
    if text.len() <= bytes {
        return text;
    }
    let mut end = bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn field(text: &str, bytes: usize) -> String {
    let clean: String = text.chars().map(|ch| if (ch as u32) < 0x20 || (0x7f..=0x9f).contains(&(ch as u32)) { ' ' } else { ch }).collect();
    base64::engine::general_purpose::STANDARD.encode(cut(&clean, bytes))
}

pub fn child_id(id: &str) -> Option<String> {
    let id: String = id.chars().map(|ch| if ch.is_ascii_alphanumeric() || "_.+-".contains(ch) { ch } else { '-' }).take(ID_CHARS).collect();
    (!id.is_empty()).then_some(id)
}

pub fn encode(status: &Status) -> String {
    let mut fields = vec![format!("state={}", status.state.name()), "app=claude-code".to_string()];
    if let Some(id) = &status.id {
        fields.push(format!("id={id}"));
    }
    if status.state == State::Blocked {
        if let Some(kind) = status.kind {
            fields.push(format!("kind={kind}"));
        }
    }
    if matches!(status.state, State::Working | State::Blocked) {
        if let Some(progress) = status.progress.filter(|progress| progress.is_finite()) {
            fields.push(format!("progress={}", ((progress + 0.5).floor()).clamp(0.0, 100.0) as i64));
        }
    }
    if let Some(title) = status.title.as_deref().filter(|title| !title.is_empty()) {
        fields.push(format!("title={}", field(title, TITLE_BYTES)));
    }
    if let Some(msg) = status.msg.as_deref().filter(|msg| !msg.is_empty()) {
        fields.push(format!("msg={}", field(msg, MSG_BYTES)));
    }
    super::osc(&[PROGRAM_STATUS, &fields.join(":")])
}

pub fn clear(id: &str) -> String {
    super::osc(&[PROGRAM_STATUS, &format!("state=clear:id={id}")])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    KeepAll,
    KeepNone,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub root: Status,
    pub children: Vec<Status>,
    pub drops: usize,
}

#[derive(Debug, Default)]
pub struct Reporter {
    sent: Vec<(String, String)>,
    mode: Option<Mode>,
    drops: usize,
    reported: bool,
}

impl Reporter {
    pub fn update(&mut self, mode: Mode, host_link: bool, report: Option<&Report>) -> String {
        let changed = self.mode != Some(mode);
        self.mode = Some(mode);
        if mode == Mode::KeepNone {
            let reset = self.forget();
            return if host_link { reset } else { String::new() };
        }
        let Some(report) = report else { return self.forget() };
        if report.drops != self.drops {
            self.drops = report.drops;
            self.sent.clear();
        }
        let wanted: Vec<(String, String)> = std::iter::once(&report.root)
            .chain(&report.children)
            .map(|status| (status.id.clone().unwrap_or_default(), encode(status)))
            .collect();
        let mut out = String::new();
        for (id, sequence) in &wanted {
            match self.sent.iter_mut().find(|(known, _)| known == id) {
                Some((_, last)) if !changed && last == sequence => {}
                Some((_, last)) => {
                    *last = sequence.clone();
                    out.push_str(sequence);
                }
                None => {
                    self.sent.push((id.clone(), sequence.clone()));
                    out.push_str(sequence);
                }
            }
        }
        let gone: Vec<String> = self.sent.iter().map(|(id, _)| id.clone()).filter(|id| !wanted.iter().any(|(known, _)| known == id)).collect();
        for id in gone {
            self.sent.retain(|(known, _)| *known != id);
            out.push_str(&clear(&id));
        }
        if out.is_empty() || self.reported {
            return out;
        }
        self.reported = true;
        if mode == Mode::KeepAll { out } else { format!("{RESET}{out}") }
    }

    fn forget(&mut self) -> String {
        let reset = if self.sent.is_empty() { String::new() } else { RESET.to_string() };
        self.sent.clear();
        reset
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    Completed,
    Stopped,
    Failed { auth: bool, failure: String },
}

#[derive(Clone, Debug, Default)]
pub struct Inputs<'a> {
    pub status: &'a str,
    pub blocked_on: Option<&'a str>,
    pub blocked_text: Option<String>,
    pub queued: bool,
    pub last_turn_end: Option<&'a TurnEnd>,
    pub signed_in_since: bool,
    pub awaited: Option<String>,
    pub working_detail: Option<String>,
    pub done_detail: Option<String>,
    pub progress: Option<f64>,
}

fn blocked_kind(label: &str) -> Option<&'static str> {
    match label {
        "permission prompt" | "sandbox request" | "worker request" | "goal proposal" => Some("permission"),
        "input needed" => Some("question"),
        _ => None,
    }
}

pub fn shown(text: &str) -> Option<String> {
    (!text.contains('\u{2026}')).then(|| crate::agentview::redact(text))
}

pub fn derive(inputs: &Inputs<'_>) -> Status {
    if inputs.status == "busy" || inputs.status == "idle" && inputs.queued {
        return Status { progress: inputs.progress, msg: inputs.working_detail.clone(), ..Status::new(State::Working) };
    }
    if inputs.status == "waiting" {
        if let Some(label) = inputs.blocked_on {
            let msg = inputs.blocked_text.as_deref().and_then(shown).unwrap_or_else(|| label.to_string());
            return Status { kind: blocked_kind(label), progress: inputs.progress, msg: Some(msg), ..Status::new(State::Blocked) };
        }
    }
    match inputs.last_turn_end {
        Some(TurnEnd::Completed) => match &inputs.awaited {
            None => Status { msg: inputs.done_detail.clone(), ..Status::new(State::Done) },
            Some(awaited) => Status { progress: inputs.progress, msg: Some(awaited.clone()), ..Status::new(State::Working) },
        },
        None | Some(TurnEnd::Stopped) => Status::new(State::Idle),
        Some(TurnEnd::Failed { auth: false, failure }) => Status { msg: Some(failure.clone()), ..Status::new(State::Error) },
        Some(TurnEnd::Failed { auth: true, failure }) => {
            if inputs.signed_in_since {
                Status::new(State::Idle)
            } else {
                Status { kind: Some("auth"), msg: Some(failure.clone()), ..Status::new(State::Blocked) }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Task<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub description: &'a str,
    pub monitor: bool,
    pub stops_on_exit: bool,
    pub ambient: bool,
    pub started_ms: u64,
    pub command: Option<&'a str>,
    pub main_session: bool,
    pub paused: bool,
}

const AGENTS: [&str; 4] = ["local_agent", "remote_agent", "in_process_teammate", "local_workflow"];

fn listed(task: &Task<'_>) -> bool {
    !task.ambient && !(task.kind == "local_bash" && task.monitor && task.stops_on_exit)
}

pub fn awaited(task: &Task<'_>, last_submit_ms: u64) -> bool {
    if !listed(task) {
        return false;
    }
    if task.kind == "local_bash" {
        return task.monitor
            || !task.stops_on_exit && task.started_ms >= last_submit_ms && !task.command.is_some_and(super::serve_watch::serves_or_watches);
    }
    !matches!(task.kind, "in_process_teammate" | "dream" | "post_turn_memory" | "monitor_ws" | "monitor_mcp")
}

pub fn children(tasks: &[Task<'_>]) -> Vec<Status> {
    let mut agents = Vec::new();
    let mut others = Vec::new();
    for task in tasks {
        let Some(id) = child_id(task.id) else { continue };
        if AGENTS.contains(&task.kind) {
            if !task.main_session {
                let state = if task.paused { State::Blocked } else { State::Working };
                agents.push(Status { id: Some(id), title: shown(task.description), ..Status::new(state) });
            }
        } else if listed(task) {
            others.push(Status { id: Some(id), title: shown(task.description), ..Status::new(State::Working) });
        }
    }
    agents.sort_by(|a, b| a.id.cmp(&b.id));
    others.sort_by(|a, b| a.id.cmp(&b.id));
    agents.extend(others);
    agents.truncate(MAX_CHILDREN);
    agents
}

static LAST_SUBMIT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn note_submit() {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as u64);
    LAST_SUBMIT_MS.store(now, std::sync::atomic::Ordering::Relaxed);
}

pub fn last_submit_ms() -> u64 {
    LAST_SUBMIT_MS.load(std::sync::atomic::Ordering::Relaxed)
}

static REPORTER: std::sync::Mutex<Option<Reporter>> = std::sync::Mutex::new(None);
static LAST_TURN_END: std::sync::Mutex<Option<(TurnEnd, usize)>> = std::sync::Mutex::new(None);
static LOGINS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SUMMARY: std::sync::Mutex<Summary> = std::sync::Mutex::new(Summary::new());
static HOOK_FAILURES: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn turn_ended(end: TurnEnd) {
    *lock(&LAST_TURN_END) = Some((end, LOGINS.load(std::sync::atomic::Ordering::Relaxed)));
    lock(&SUMMARY).turn_ended();
}

pub fn last_turn_end() -> Option<TurnEnd> {
    lock(&LAST_TURN_END).as_ref().map(|(end, _)| end.clone())
}

pub fn login_completed() {
    LOGINS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub fn signed_in_since() -> bool {
    lock(&LAST_TURN_END).as_ref().is_some_and(|(_, logins)| *logins != LOGINS.load(std::sync::atomic::Ordering::Relaxed))
}

const CLASSIFY_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug)]
pub struct Summary {
    text: Option<String>,
    generation: u64,
    seen: u64,
    emitted: String,
    classified_at: Option<std::time::Instant>,
    done: Option<String>,
}

impl Summary {
    pub const fn new() -> Summary {
        Summary { text: None, generation: 0, seen: 0, emitted: String::new(), classified_at: None, done: None }
    }

    fn set(&mut self, text: Option<String>) {
        if self.text != text {
            self.text = text;
            self.generation += 1;
        }
    }

    pub fn turn_started(&mut self) {
        self.set(None);
    }

    pub fn turn_ended(&mut self) {
        self.emitted.clear();
        self.classified_at = None;
    }

    pub fn tools_starting(&mut self, now: std::time::Instant, detail: impl FnOnce() -> String) {
        if self.classified_at.is_some_and(|at| now.duration_since(at) < CLASSIFY_EVERY) {
            return;
        }
        self.classified_at = Some(now);
        let detail = detail();
        if detail == self.emitted {
            return;
        }
        self.emitted = detail.clone();
        self.set((!detail.is_empty()).then_some(detail));
    }

    pub fn working_detail(&mut self, waiting: bool) -> Option<String> {
        if waiting {
            self.seen = self.generation;
        }
        if self.generation == self.seen { None } else { self.text.clone() }
    }
}

pub fn turn_started() {
    lock(&SUMMARY).turn_started();
}

pub fn tools_starting(detail: impl FnOnce() -> String) {
    lock(&SUMMARY).tools_starting(std::time::Instant::now(), detail);
}

pub fn working_detail(waiting: bool) -> Option<String> {
    lock(&SUMMARY).working_detail(waiting)
}

pub fn post_turn_summary(detail: Option<String>) {
    lock(&SUMMARY).done = detail;
}

pub fn done_detail() -> Option<String> {
    lock(&SUMMARY).done.clone()
}

pub fn one_line(text: &str) -> String {
    crate::tui::agents_panel::cap_units(&text.split_whitespace().collect::<Vec<_>>().join(" "), crate::tui::agents_panel::FIELD_UNITS)
}

const HOOK_JSON_INVALID: &str = "Hook JSON output validation failed \u{2014} ";
const HOOK_FAILURES_KEPT: usize = 8;

pub fn hook_failure_text(event: &str, stderr: &str) -> String {
    let line = stderr.split('\n').map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    match line.strip_prefix(HOOK_JSON_INVALID) {
        Some(rest) => format!("{event} hook output invalid: {rest}"),
        None if line.is_empty() => format!("{event} hook failed to run"),
        None => format!("{event} hook failed: {line}"),
    }
}

pub fn note_hook_failure(tool_use_id: &str, text: String, asking: Option<&str>) {
    let mut failures = lock(&HOOK_FAILURES);
    failures.retain(|(id, _)| id != tool_use_id);
    failures.push((tool_use_id.to_string(), text));
    if failures.len() > HOOK_FAILURES_KEPT {
        if let Some(index) = failures.iter().position(|(id, _)| Some(id.as_str()) != asking) {
            failures.remove(index);
        }
    }
}

pub fn clear_hook_failure(tool_use_id: &str) {
    lock(&HOOK_FAILURES).retain(|(id, _)| id != tool_use_id);
}

pub fn ask_text(tool_use_id: Option<&str>, text: String) -> String {
    let failures = lock(&HOOK_FAILURES);
    let Some((_, failure)) = tool_use_id.and_then(|asked| failures.iter().find(|(id, _)| id == asked)) else { return text };
    let printable: String = failure.chars().map(|ch| if (' '..='~').contains(&ch) { ch } else { ' ' }).collect();
    let mut failure = printable.trim().to_string();
    while failure.contains("  ") {
        failure = failure.replace("  ", " ");
    }
    one_line(&format!("{} \u{b7} {text}", crate::tui::agents_panel::cap_units(&failure, 240)))
}

pub fn report(mode: Mode, report: Option<&Report>) {
    let bytes = REPORTER.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(Reporter::default).update(mode, false, report);
    if !bytes.is_empty() {
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = out.write_all(bytes.as_bytes());
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bel(text: &str) -> String {
        text.replace("\x1b\\", "\x07")
    }

    #[test]
    fn a_status_encodes_its_fields_in_order_with_cut_base64_text() {
        let working = Status { progress: Some(41.6), msg: Some("Reading\nfiles".into()), ..Status::new(State::Working) };
        assert_eq!(bel(&encode(&working)), "\x1b]7501;state=working:app=claude-code:progress=42:msg=UmVhZGluZyBmaWxlcw==\x07");
        let done = Status { kind: Some("question"), progress: Some(10.0), ..Status::new(State::Done) };
        assert_eq!(bel(&encode(&done)), "\x1b]7501;state=done:app=claude-code\x07");
        let blocked = Status { id: Some("a1".into()), kind: Some("permission"), progress: Some(150.0), ..Status::new(State::Blocked) };
        assert_eq!(bel(&encode(&blocked)), "\x1b]7501;state=blocked:app=claude-code:id=a1:kind=permission:progress=100\x07");
        let long = Status { title: Some("é".repeat(200)), ..Status::new(State::Idle) };
        let encoded = bel(&encode(&long));
        let title = encoded.split("title=").nth(1).unwrap().trim_end_matches('\x07');
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(title).unwrap().len(), 192);
        assert_eq!(child_id("task/42 é"), Some("task-42--".into()));
        assert_eq!(child_id(""), None);
    }

    #[test]
    fn the_reporter_writes_changes_only_and_clears_what_it_dropped() {
        let mut reporter = Reporter::default();
        let busy = Report { root: Status::new(State::Working), children: vec![Status { id: Some("t1".into()), ..Status::new(State::Working) }], drops: 0 };
        assert_eq!(reporter.update(Mode::KeepNone, false, Some(&busy)), "");
        let first = bel(&reporter.update(Mode::KeepAll, false, Some(&busy)));
        assert_eq!(first, "\x1b]7501;state=working:app=claude-code\x07\x1b]7501;state=working:app=claude-code:id=t1\x07");
        assert_eq!(reporter.update(Mode::KeepAll, false, Some(&busy)), "");
        let done = Report { root: Status::new(State::Done), children: Vec::new(), drops: 0 };
        assert_eq!(bel(&reporter.update(Mode::KeepAll, false, Some(&done))), "\x1b]7501;state=done:app=claude-code\x07\x1b]7501;state=clear:id=t1\x07");
        let marked = Report { drops: 1, ..done };
        assert_eq!(bel(&reporter.update(Mode::KeepAll, false, Some(&marked))), "\x1b]7501;state=done:app=claude-code\x07");
        assert_eq!(reporter.update(Mode::KeepNone, false, Some(&marked)), "");
    }

    #[test]
    fn the_state_follows_presence_then_the_last_turn() {
        let base = Inputs { status: "idle", ..Inputs::default() };
        assert_eq!(derive(&base).state, State::Idle);
        let busy = Inputs { status: "busy", progress: Some(50.0), ..base.clone() };
        assert_eq!(derive(&busy), Status { progress: Some(50.0), ..Status::new(State::Working) });
        let asked = Inputs { status: "waiting", blocked_on: Some("permission prompt"), blocked_text: Some("Bash: ls".into()), ..base.clone() };
        assert_eq!(derive(&asked), Status { kind: Some("permission"), msg: Some("Bash: ls".into()), ..Status::new(State::Blocked) });
        let dialog = Inputs { status: "waiting", blocked_on: Some("dialog open"), ..base.clone() };
        assert_eq!(derive(&dialog), Status { msg: Some("dialog open".into()), ..Status::new(State::Blocked) });
        let completed = TurnEnd::Completed;
        let done = Inputs { last_turn_end: Some(&completed), ..base.clone() };
        assert_eq!(derive(&done).state, State::Done);
        let still = Inputs { awaited: Some("1 shell still running".into()), ..done.clone() };
        assert_eq!(derive(&still), Status { msg: Some("1 shell still running".into()), ..Status::new(State::Working) });
        let failed = TurnEnd::Failed { auth: true, failure: "Not logged in".into() };
        let auth = Inputs { last_turn_end: Some(&failed), ..base.clone() };
        assert_eq!(derive(&auth), Status { kind: Some("auth"), msg: Some("Not logged in".into()), ..Status::new(State::Blocked) });
        let error = TurnEnd::Failed { auth: false, failure: "API Error: 500".into() };
        assert_eq!(derive(&Inputs { last_turn_end: Some(&error), ..base }).state, State::Error);
    }

    #[test]
    fn the_task_summary_follows_the_classifier_until_the_session_waits() {
        let start = std::time::Instant::now();
        let mut summary = Summary::new();
        summary.tools_starting(start, || "Reading src/main.rs".into());
        assert_eq!(summary.working_detail(false).as_deref(), Some("Reading src/main.rs"));
        summary.tools_starting(start + std::time::Duration::from_secs(4), || "Running tests".into());
        assert_eq!(summary.working_detail(false).as_deref(), Some("Reading src/main.rs"));
        assert_eq!(summary.working_detail(true), None);
        assert_eq!(summary.working_detail(false), None);
        summary.tools_starting(start + std::time::Duration::from_secs(6), || "Running tests".into());
        assert_eq!(summary.working_detail(false).as_deref(), Some("Running tests"));
        summary.turn_started();
        assert_eq!(summary.working_detail(false), None);
        summary.tools_starting(start + std::time::Duration::from_secs(12), || "Running tests".into());
        assert_eq!(summary.working_detail(false), None);
        summary.turn_ended();
        summary.tools_starting(start + std::time::Duration::from_secs(13), || "Running tests".into());
        assert_eq!(summary.working_detail(false).as_deref(), Some("Running tests"));
    }

    #[test]
    fn a_done_turn_waits_only_on_new_shells_that_end_monitors_and_agents() {
        let shell = |command: &'static str, started_ms: u64| Task { id: "b1", kind: "local_bash", command: Some(command), started_ms, ..Task::default() };
        assert!(awaited(&shell("npm test", 2_000), 1_000));
        assert!(!awaited(&shell("npm test", 500), 1_000));
        assert!(!awaited(&shell("npm run dev", 2_000), 1_000));
        assert!(!awaited(&shell("cargo watch -x test", 2_000), 1_000));
        let monitor = Task { id: "m1", kind: "local_bash", monitor: true, ..Task::default() };
        assert!(awaited(&monitor, u64::MAX));
        let plugin = Task { stops_on_exit: true, ..monitor };
        assert!(!awaited(&plugin, 0));
        assert!(awaited(&Task { id: "a1", kind: "local_agent", ..Task::default() }, 0));
        assert!(awaited(&Task { id: "t1", kind: "mcp_task", ..Task::default() }, 0));
        assert!(!awaited(&Task { id: "p1", kind: "in_process_teammate", ..Task::default() }, 0));
        assert!(!awaited(&Task { id: "w1", kind: "monitor_ws", ambient: true, ..Task::default() }, 0));

        let tasks = [
            Task { id: "wf", kind: "local_workflow", description: "Sweep", paused: true, ..Task::default() },
            Task { id: "main", kind: "local_agent", main_session: true, ..Task::default() },
            Task { id: "ag", kind: "local_agent", description: "Review", ..Task::default() },
            Task { id: "pm", ..plugin },
            Task { id: "sh", ..shell("npm run dev", 0) },
        ];
        let shown: Vec<(Option<String>, State)> = children(&tasks).into_iter().map(|child| (child.id, child.state)).collect();
        assert_eq!(
            shown,
            vec![(Some("ag".into()), State::Working), (Some("wf".into()), State::Blocked), (Some("sh".into()), State::Working)]
        );
    }

    #[test]
    fn a_failed_hook_leads_the_words_of_its_calls_ask() {
        assert_eq!(hook_failure_text("PreToolUse", "\n  boom: no such file\nmore"), "PreToolUse hook failed: boom: no such file");
        assert_eq!(hook_failure_text("PermissionRequest", " \n"), "PermissionRequest hook failed to run");
        assert_eq!(
            hook_failure_text("PreToolUse", "Hook JSON output validation failed \u{2014} decision: bad"),
            "PreToolUse hook output invalid: decision: bad"
        );
        note_hook_failure("toolu_osc_hook", "PreToolUse hook failed: caf\u{e9}  \t x".into(), None);
        assert_eq!(ask_text(Some("toolu_osc_hook"), "approve Bash: ls".into()), "PreToolUse hook failed: caf x \u{b7} approve Bash: ls");
        clear_hook_failure("toolu_osc_hook");
        assert_eq!(ask_text(Some("toolu_osc_hook"), "approve Bash: ls".into()), "approve Bash: ls");
    }
}
