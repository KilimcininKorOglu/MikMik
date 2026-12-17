use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::config;

#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
const DESKTOP_APP: &str = "/Applications/Claude.app";
const MINIMUM_DESKTOP: (u64, u64, u64) = (1, 1, 9669);
const PICK_HINT: &str = "Run `claude --resume` to pick a session, then /desktop inside it.";
const COMBINABLE: &[&str] = &["desktop", "continue", "resume", "debug", "debugToStderr", "debugFile", "verbose"];

pub struct Request<'a> {
    pub continue_session: bool,
    pub resume: Option<&'a str>,
    pub non_interactive: bool,
    pub prompt: &'a str,
    pub piped_stdin: bool,
    pub cwd: &'a Path,
}

enum Target {
    Resume(String),
    NewSession(String),
}

fn refuse(message: &str) -> i32 {
    crate::console::cli_error!("{message}");
    1
}

fn attribute(name: &str) -> String {
    let mut parts = name.split('-');
    let mut out = parts.next().unwrap_or("").to_string();
    for part in parts {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

const DECLARED: &[&str] = &[
    "-d, --debug [filter]",
    "-d2e, --debug-to-stderr",
    "--debug-file <path>",
    "--verbose",
    "-p, --print",
    "--bare",
    "--safe-mode",
    "--init",
    "--init-only",
    "--maintenance",
    "--output-format <format>",
    "--json-schema <schema>",
    "--include-hook-events",
    "--include-partial-messages",
    "--forward-subagent-text",
    "--session-mirror",
    "--await-claim",
    "--input-format <format>",
    "--await-initialize",
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--thinking <mode>",
    "--thinking-display <display>",
    "--max-thinking-tokens <tokens>",
    "--max-turns <turns>",
    "--max-budget-usd <amount>",
    "--task-budget <tokens>",
    "--replay-user-messages",
    "--prompt-suggestions [value]",
    "--enable-auth-status",
    "--allowedTools, --allowed-tools <tools...>",
    "--tools <tools...>",
    "--restricted",
    "--disallowedTools, --disallowed-tools <tools...>",
    "--mcp-config <configs...>",
    "--permission-prompt-tool <tool>",
    "--permission-prompts <target>",
    "--system-prompt <prompt>",
    "--system-prompt-file <file>",
    "--append-system-prompt <prompt>",
    "--append-system-prompt-file <file>",
    "--system-prompt-snapshot <on|off>",
    "--append-subagent-system-prompt <prompt>",
    "--append-subagent-system-prompt-file <file>",
    "--plan-mode-instructions <instructions>",
    "--exclude-dynamic-system-prompt-sections",
    "--permission-mode <mode>",
    "--inherit-permission-mode <mode>",
    "-c, --continue",
    "-r, --resume [value]",
    "--fork-session",
    "--watch-artifact <artifact>",
    "--watch-artifact-no-autoreact <artifact>",
    "--prefill <text>",
    "--deep-link-origin",
    "--deep-link-repo <slug>",
    "--deep-link-last-fetch <ms>",
    "--prefill-b64 <b64>",
    "--deep-link-cwd-b64 <b64>",
    "--from-pr [value]",
    "--no-session-persistence",
    "--resume-session-at <message id>",
    "--resume-drops-turn <message id>",
    "--reply-on-resume",
    "--rewind-files <user-message-id>",
    "--model <model>",
    "--include-unsupported-models",
    "--effort <level>",
    "--fast-mode <on|off>",
    "--agent <agent>",
    "--betas <betas...>",
    "--fallback-model <model>",
    "--workload <tag>",
    "--settings <file-or-json>",
    "--client-data-url <url>",
    "--allow-other-models",
    "--managed-settings <json>",
    "--host-auth-is-org-sign-in",
    "--add-dir <directories...>",
    "--project-config-root <dir>",
    "--ide",
    "--desktop",
    "--strict-mcp-config",
    "--session-id <uuid>",
    "-n, --name <name>",
    "--agents <json-or-file>",
    "--setting-sources <sources>",
    "--plugin-dir <path>",
    "--plugin-dir-no-mcp <path>",
    "--plugin-url <url>",
    "--disable-slash-commands",
    "--chrome",
    "--no-chrome",
    "--file <specs...>",
    "-w, --worktree [name]",
    "--tmux",
    "--advisor <model>",
    "--autocompact <auto|tokens>",
    "--enable-auto-mode",
    "--proactivity <level>",
    "--bg, --background",
    "--messaging-socket-path <path>",
    "--brief",
    "--ax-screen-reader",
    "--channels <servers...>",
    "--dangerously-load-development-channels <servers...>",
    "--agent-id <id>",
    "--agent-name <name>",
    "--team-name <name>",
    "--agent-color <color>",
    "--plan-mode-required",
    "--parent-session-id <id>",
    "--teammate-mode <mode>",
    "--agent-type <type>",
    "--sdk-url <url>",
    "--runner-declares <names>",
    "--teleport [session]",
    "--cloud [description|session_id|url]",
    "--forward-home-settings <true|false>",
    "--remote [description|session_id|url]",
    "--attach-serve <session_id>",
    "--environment <environment_id>",
    "--pool <pool_id>",
    "--correlation-id <id>",
    "--ref <ref>",
    "--on-branch <branch>",
    "--remote-control [name]",
    "--rc [name]",
    "--remote-control-session-name-prefix <prefix>",
];

struct Declared {
    flags: Vec<&'static str>,
    long: &'static str,
    attribute: String,
    negate: bool,
    required: bool,
    optional: bool,
    variadic: bool,
}

fn declared() -> Vec<Declared> {
    DECLARED
        .iter()
        .map(|spec| {
            let flags: Vec<&'static str> = spec.split([',', ' ']).filter(|part| part.starts_with('-')).collect();
            let long = flags.iter().rev().find(|flag| flag.starts_with("--")).copied().unwrap_or(flags[0]);
            let name = long.trim_start_matches('-');
            let negate = name.starts_with("no-");
            Declared {
                attribute: attribute(name.strip_prefix("no-").unwrap_or(name)),
                flags,
                long,
                negate,
                required: spec.contains('<'),
                optional: !spec.contains('<') && spec.contains('['),
                variadic: spec.contains("..."),
            }
        })
        .collect()
}

fn supplied_options(args: &[String]) -> Vec<(String, &'static str)> {
    let options = declared();
    let find = |token: &str| options.iter().position(|option| option.flags.iter().any(|flag| *flag == token));
    // Attribute → whether its last occurrence was a negated spelling.
    let mut given: Vec<(String, bool)> = Vec::new();
    let mut record = |option: &Declared| match given.iter_mut().find(|(key, _)| *key == option.attribute) {
        Some(entry) => entry.1 = option.negate,
        None => given.push((option.attribute.clone(), option.negate)),
    };
    let next_is_value = |at: usize| args.get(at).is_some_and(|next| !next.starts_with('-'));
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            break;
        }
        let (found, inline) = match find(arg) {
            Some(found) => (Some(found), false),
            None if arg.starts_with("--") => match arg.split_once('=') {
                Some((name, _)) => (find(name), true),
                None => (None, false),
            },
            None => (None, false),
        };
        if let Some(found) = found {
            let option = &options[found];
            record(option);
            if !inline {
                if option.required && index + 1 < args.len() {
                    index += 1;
                } else if option.optional && next_is_value(index + 1) {
                    index += 1;
                }
                if option.variadic {
                    while next_is_value(index + 1) {
                        index += 1;
                    }
                }
            }
        } else if arg.len() > 1 && arg.starts_with('-') && !arg.starts_with("--") {
            let shorts: Vec<char> = arg.chars().skip(1).collect();
            for (at, short) in shorts.iter().enumerate() {
                let Some(found) = find(&format!("-{short}")) else { break };
                let option = &options[found];
                record(option);
                if option.required || option.optional {
                    let attached = at + 1 < shorts.len();
                    if !attached && index + 1 < args.len() && (option.required || next_is_value(index + 1)) {
                        index += 1;
                    }
                    break;
                }
            }
        }
        index += 1;
    }
    let mut supplied: Vec<(usize, String, &'static str)> = given
        .into_iter()
        .map(|(key, negated)| {
            let first = options.iter().position(|option| option.attribute == key).unwrap_or(usize::MAX);
            let shown = options
                .iter()
                .find(|option| option.attribute == key && option.negate == negated)
                .or_else(|| options.get(first))
                .map_or("", |option| option.long);
            (first, key, shown)
        })
        .collect();
    supplied.sort_by_key(|(first, _, _)| *first);
    supplied.into_iter().map(|(_, key, flag)| (key, flag)).collect()
}

fn launch_truthy(name: &str) -> bool {
    config::launch_env(name).is_some_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn uuid(text: &str) -> bool {
    static UUID: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").expect("valid regex")
    });
    UUID.is_match(text)
}

struct Transcript {
    listed: bool,
    bookkeeping_only: bool,
    session_kind: Option<String>,
    continued_in: Option<String>,
}

const CONVERSATION_ROW: &str = "\"parentUuid\":";

fn first_string(text: &str, key: &str) -> Option<String> {
    [format!("\"{key}\":\""), format!("\"{key}\": \"")].iter().find_map(|marker| {
        let start = text.find(marker.as_str())? + marker.len();
        let rest = &text[start..];
        let mut end = 0;
        let bytes = rest.as_bytes();
        while end < bytes.len() {
            match bytes[end] {
                b'\\' => end += 2,
                b'"' => return serde_json::from_str::<String>(&format!("\"{}\"", &rest[..end])).ok().or_else(|| Some(rest[..end].to_string())),
                _ => end += 1,
            }
        }
        None
    })
}

fn finished_message(row: &serde_json::Value) -> bool {
    match row.get("type").and_then(serde_json::Value::as_str) {
        Some("assistant") => {
            row.get("isApiErrorMessage") != Some(&serde_json::Value::Bool(true))
                && row.pointer("/message/stop_reason").is_some_and(serde_json::Value::is_string)
        }
        Some("user") => match row.pointer("/message/content") {
            Some(serde_json::Value::String(_)) => true,
            Some(serde_json::Value::Array(blocks)) => blocks
                .iter()
                .any(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text")),
            _ => false,
        },
        _ => false,
    }
}

fn continued_in(text: &str) -> Option<String> {
    const MARKER: &str = "\"type\":\"continued-in\"";
    if !text.contains(MARKER) {
        return None;
    }
    for line in text.lines().rev() {
        let marker = line.contains(MARKER);
        let message = line.contains("\"type\":\"user\"") || line.contains("\"type\":\"assistant\"");
        if !marker && !message {
            continue;
        }
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if marker {
            if let Some(next) = row.get("continuedInSessionId").and_then(serde_json::Value::as_str).filter(|id| uuid(id)) {
                return Some(next.to_string());
            }
        }
        if message && finished_message(&row) {
            return None;
        }
    }
    None
}

fn recorded_cwd(text: &str) -> Option<String> {
    let parse = |line: &str| serde_json::from_str::<serde_json::Value>(line).ok();
    let relocated = text.lines().rev().filter(|line| line.contains("\"relocatedCwd\":") && line.contains("\"type\":\"relocated\"")).find_map(|line| {
        let row = parse(line)?;
        (row.get("type")?.as_str()? == "relocated").then(|| row.get("relocatedCwd")?.as_str().map(str::to_string)).flatten()
    });
    relocated.or_else(|| {
        text.lines()
            .filter(|line| line.contains("\"cwd\":"))
            .find_map(|line| parse(line)?.get("cwd")?.as_str().map(str::to_string))
    })
}

fn same_slug_elsewhere(a: &str, b: &str) -> bool {
    let slug = |path: &str| config::encode_project_path(Path::new(path)).to_lowercase();
    slug(a) == slug(b) && a.to_lowercase() != b.to_lowercase()
}

fn other_directory_same_slug(recorded: &str, cwd: &Path) -> bool {
    let here = cwd.to_string_lossy();
    if !same_slug_elsewhere(recorded, &here) {
        return false;
    }
    let unsafe_path = |path: &str| path.starts_with("//") || path.split('/').any(|part| part == "..");
    if unsafe_path(recorded) || unsafe_path(&here) {
        return false;
    }
    let Ok(real) = crate::platform::canonicalize(recorded) else { return false };
    let real_here = crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    same_slug_elsewhere(&real.to_string_lossy(), &real_here.to_string_lossy())
}

fn loop_session(text: &str) -> bool {
    let mut lines = text.split('\n').peekable();
    while let Some(line) = lines.next() {
        if !line.contains("\"type\":\"user\"") && !line.contains("\"type\": \"user\"") || line.contains("\"tool_result\"") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
            if lines.peek().is_none() {
                return line.contains("<command-name>/loop</command-name>");
            }
            continue;
        };
        if row.get("type").and_then(serde_json::Value::as_str) != Some("user")
            || row.get("isMeta") == Some(&serde_json::Value::Bool(true))
            || row.get("isCompactSummary") == Some(&serde_json::Value::Bool(true))
        {
            continue;
        }
        let texts: Vec<&str> = match row.pointer("/message/content") {
            Some(serde_json::Value::String(text)) => vec![text.as_str()],
            Some(serde_json::Value::Array(blocks)) => {
                if blocks.iter().any(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")) {
                    continue;
                }
                blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                    .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
                    .collect()
            }
            _ => continue,
        };
        return texts.iter().any(|text| text.contains("<command-name>/loop</command-name>"));
    }
    false
}

const SDK_ENTRYPOINTS: &[&str] = &["sdk-cli", "sdk-ts", "sdk-py"];

fn read_transcript(path: &Path, cwd: &Path) -> Option<Transcript> {
    let text = std::fs::read_to_string(path).ok()?;
    if text.is_empty() {
        return Some(Transcript { listed: true, bookkeeping_only: true, session_kind: None, continued_in: None });
    }
    let first_row = text.lines().find(|line| line.contains(CONVERSATION_ROW)).unwrap_or(text.as_str());
    let session_kind = first_string(first_row, "sessionKind").filter(|kind| matches!(kind.as_str(), "bg" | "daemon" | "daemon-worker"));
    let sidechain = text.contains("\"isSidechain\":true") || text.contains("\"isSidechain\": true");
    let sdk_caller = crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").is_ok_and(|entry| SDK_ENTRYPOINTS.contains(&entry.as_str()));
    let sdk_session = first_string(&text, "entrypoint").is_some_and(|entry| SDK_ENTRYPOINTS.contains(&entry.as_str()));
    let listed = !recorded_cwd(&text).is_some_and(|recorded| other_directory_same_slug(&recorded, cwd))
        && !sidechain
        && first_string(&text, "teamName").is_none()
        && !matches!(session_kind.as_deref(), Some("daemon" | "daemon-worker"))
        && (sdk_caller || (!sdk_session && !loop_session(&text)));
    Some(Transcript {
        listed,
        bookkeeping_only: !text.contains(CONVERSATION_ROW),
        session_kind,
        continued_in: continued_in(&text),
    })
}

fn superseded(path: &Path, next: &str) -> bool {
    let target = path.with_file_name(format!("{next}.jsonl"));
    std::fs::read_to_string(target).is_ok_and(|text| text.contains(CONVERSATION_ROW))
}

fn newest_session(cwd: &Path) -> Result<(String, PathBuf), String> {
    let held = crate::agentview::background_conversations();
    let holder = |id: &str| held.as_ref().and_then(|held| held.iter().find(|(held_id, _)| held_id == id));
    for session in crate::session::list_sessions(cwd) {
        let Some(transcript) = read_transcript(&session.path, cwd) else { continue };
        if !transcript.listed || transcript.bookkeeping_only {
            continue;
        }
        if let Some(next) = &transcript.continued_in {
            if let Some((_, provable)) = holder(next) {
                return Err(if *provable {
                    format!("Your most recent conversation is running in the background (session {next}). Use `claude agents` to find and attach to it, or `claude --resume` to pick another session.")
                } else {
                    format!("Your most recent conversation moved to a background session ({next}) registered from another machine or container, so this one can't tell whether it is still running. Use `claude --resume` to pick a session.")
                });
            }
            if superseded(&session.path, next) {
                continue;
            }
        }
        if holder(&session.id).is_some() {
            continue;
        }
        if held.is_none() && (transcript.session_kind.is_some() || transcript.continued_in.is_some()) {
            continue;
        }
        return Ok((session.id, session.path));
    }
    Err("No session in this directory to continue. Run `claude --desktop` to start a new one in Claude Desktop.".into())
}

fn transcript_path(id: &str, cwd: &Path) -> Option<PathBuf> {
    let name = format!("{id}.jsonl");
    let filled = |path: &Path| std::fs::metadata(path).is_ok_and(|meta| meta.len() > 0);
    let own = config::project_dir(cwd).join(&name);
    if filled(&own) {
        return Some(own);
    }
    std::fs::read_dir(config::config_dir().join("projects"))
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(&name))
        .find(|path| filled(path))
}

fn organization_mark(id: &str, path: Option<&Path>, listed: Option<&crate::session_owner::Owner>) -> Option<String> {
    let lead = crate::session_owner::NOT_OPENED;
    crate::session_owner::refusal(listed, lead).or_else(|| {
        if !crate::session_owner::marks_now() || !crate::session_owner::gate() {
            return None;
        }
        let owner = crate::session_owner::file_owner(path?, id);
        crate::session_owner::refusal(owner.as_ref(), lead)
    })
}

fn holder_refusal(session_id: &str) -> Option<String> {
    let holders = crate::agentview::session_holders(session_id);
    if holders.iter().any(|holder| holder.interactive) {
        return Some(format!("Session {session_id} is open in another terminal. Run /desktop there instead."));
    }
    let holder = holders.into_iter().next()?;
    let job = holder
        .job
        .filter(|job| crate::bg::session_in_background(session_id).as_deref() == Some(job.as_str()));
    Some(match job {
        Some(job) => format!(
            "That session is running in the background ({job}). Run `claude attach {job}` to open it, or `claude stop {job}` first to resume it here."
        ),
        None => "That session is running in the background. Run `claude agents` to find it and open it, or stop it there first to resume it here.".into(),
    })
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn coerce(text: &str) -> Option<(u64, u64, u64)> {
    static RUN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(\d{1,16})(?:\.(\d{1,16}))?(?:\.(\d{1,16}))?").expect("valid regex"));
    let captures = RUN.captures(text)?;
    let part = |index: usize| -> Option<u64> { captures.get(index).map_or(Some(0), |found| found.as_str().parse().ok()) };
    Some((part(1)?, part(2)?, part(3)?))
}

fn detail_text(text: &str) -> String {
    let line = text.split('\n').next().unwrap_or("");
    let cleaned: String = line
        .chars()
        .map(|c| if matches!(c, '`' | '\u{ff40}' | '\u{02cb}' | '\u{1fef}' | '\u{2035}') { '\'' } else { c })
        .filter(|c| !c.is_control())
        .collect();
    if cleaned.chars().count() > 200 {
        format!("{}\u{2026}", cleaned.chars().take(200).collect::<String>())
    } else {
        cleaned
    }
}

pub enum Installed {
    Missing,
    TooOld(String),
    Ready,
}

pub fn installed() -> Installed {
    #[cfg(target_os = "linux")]
    let found: Option<Option<String>> = if linux::registered() { Some(None) } else { None };
    #[cfg(windows)]
    let found = windows::find();
    #[cfg(not(any(target_os = "linux", windows)))]
    let found = mac::find();
    match found {
        None => Installed::Missing,
        Some(Some(version)) if !coerce(&version).is_some_and(|found| found >= MINIMUM_DESKTOP) => Installed::TooOld(version.chars().take(40).collect()),
        Some(_) => Installed::Ready,
    }
}

pub fn present() -> bool {
    #[cfg(target_os = "linux")]
    return linux::registered();
    #[cfg(windows)]
    return windows::registered();
    #[cfg(not(any(target_os = "linux", windows)))]
    return Path::new(DESKTOP_APP).exists() || mac::in_home().is_some();
}

pub const MINIMUM_VERSION: &str = "1.1.9669";

pub const LEARN_MORE: &str = "https://clau.de/desktop";

#[cfg(target_os = "macos")]
pub const DOWNLOAD_URL: &str = "https://claude.ai/api/desktop/darwin/universal/dmg/latest/redirect";
#[cfg(target_os = "linux")]
pub const DOWNLOAD_URL: &str = "https://claude.ai/download";
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub const DOWNLOAD_URL: &str = "https://claude.ai/api/desktop/win32/x64/setup/latest/redirect";

fn session_target(session_id: &str, cwd: &Path, transcript: Option<&Path>) -> Target {
    if transcript.is_some() {
        Target::Resume(session_id.to_string())
    } else {
        Target::NewSession(cwd.to_string_lossy().into_owned())
    }
}

pub fn open_session(session_id: &str) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let path = transcript_path(session_id, &cwd);
    let owner = crate::session_owner::current(session_id, path.as_deref().unwrap_or_else(|| Path::new("")));
    if let Some(message) = crate::session_owner::refusal(owner.as_ref(), "This session wasn't handed over to Claude Desktop.") {
        return Err(message);
    }
    open_in_desktop(&session_target(session_id, &cwd, path.as_deref()))
}

fn open_in_desktop(target: &Target) -> Result<(), String> {
    let url = match target {
        Target::Resume(id) => format!("claude://resume?session={id}"),
        Target::NewSession(folder) => format!("claude://code/new?folder={}", crate::claudeai_plugins::uri_component(folder)),
    };
    match installed() {
        Installed::Missing => return Err("Claude Desktop is not installed. Install it from https://claude.ai/download".into()),
        Installed::TooOld(version) => return Err(format!("Claude Desktop {version} is too old. Update to {MINIMUM_VERSION} or later.")),
        Installed::Ready => {}
    }
    #[cfg(target_os = "linux")]
    let opened = linux::open(&url);
    #[cfg(windows)]
    let opened = windows::open(&url);
    #[cfg(not(any(target_os = "linux", windows)))]
    let opened = mac::open(&url);
    opened.map_err(|detail| format!("Couldn't open Claude Desktop ({detail}). Open Claude Desktop and try again."))
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn opener_failure(name: &str, run: std::io::Result<std::process::Output>) -> Result<(), String> {
    match run {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let head = match output.status.code() {
                Some(code) => format!("`{name}` exited {code}"),
                None => format!("`{name}` failed"),
            };
            let tail = detail_text(String::from_utf8_lossy(&output.stderr).trim()).trim_end_matches('.').to_string();
            Err(if tail.is_empty() { head } else { format!("{head}: {tail}") })
        }
        Err(error) => {
            let tail = detail_text(&error.to_string()).trim_end_matches('.').to_string();
            Err(if tail.is_empty() { format!("`{name}` failed") } else { format!("`{name}` failed: {tail}") })
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod mac {
    use std::path::{Path, PathBuf};
    use std::process::Stdio;

    const BUNDLE_ID: &str = "com.anthropic.claudefordesktop";

    fn plist(app: &Path, key: &str) -> Option<String> {
        let output = crate::platform::command("defaults").arg("read").arg(app.join("Contents/Info.plist")).arg(key).stdin(Stdio::null()).output().ok()?;
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (output.status.success() && !value.is_empty()).then_some(value)
    }

    pub(super) fn in_home() -> Option<PathBuf> {
        let app = crate::platform::home_dir()?.join("Applications").join("Claude.app");
        (app.exists() && plist(&app, "CFBundleIdentifier").as_deref() == Some(BUNDLE_ID)).then_some(app)
    }

    pub(super) fn find() -> Option<Option<String>> {
        let system = Path::new(super::DESKTOP_APP);
        if system.exists() {
            return Some(plist(system, "CFBundleShortVersionString"));
        }
        let home = in_home()?;
        Some(plist(&home, "CFBundleShortVersionString"))
    }

    pub(super) fn open(url: &str) -> Result<(), String> {
        let mut command = crate::platform::command("open");
        command.arg(url).stdin(Stdio::null());
        if crate::config::growthbook_safe_gate("bot_protected_tengu_tidy_clock", true) {
            command.current_dir("/");
        }
        super::opener_failure("open", command.output())
    }
}

#[cfg(windows)]
mod windows {
    use std::process::Stdio;

    const PACKAGES: &str = "HKEY_CURRENT_USER\\Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\CurrentVersion\\AppModel\\Repository\\Packages";

    fn reg(args: &[&str]) -> Option<std::process::Output> {
        crate::runtime_env::command("reg").args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()
    }

    fn version() -> Option<String> {
        static MSIX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?im)\\(?:Claude_[^\\\s]+_pzs8sxrjxfjjc|AnthropicPBC\.Claude_[^\\\s]+_fnn82j28hfe8t)\s*$").expect("valid pattern")
        });
        let local = crate::runtime_env::var("LOCALAPPDATA").ok().filter(|dir| !dir.is_empty())?;
        let packages = reg(&["query", PACKAGES, "/f", "Claude_", "/k"]).map(|output| String::from_utf8_lossy(&output.stdout).into_owned()).unwrap_or_default();
        if MSIX.is_match(&packages) {
            return None;
        }
        let entries = std::fs::read_dir(std::path::Path::new(&local).join("AnthropicClaude")).ok()?;
        entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().and_then(|name| name.strip_prefix("app-")).map(str::to_string))
            .filter_map(|version| super::coerce(&version).map(|parsed| (parsed, version)))
            .max_by_key(|(parsed, _)| *parsed)
            .map(|(_, version)| version)
    }

    pub(super) fn registered() -> bool {
        reg(&["query", "HKEY_CLASSES_ROOT\\claude", "/ve"]).is_some_and(|output| output.status.success())
    }

    pub(super) fn find() -> Option<Option<String>> {
        registered().then(version)
    }

    pub(super) fn open(url: &str) -> Result<(), String> {
        static DRIVE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z]:[\\/]").expect("valid pattern"));
        let root = crate::runtime_env::var("SYSTEMROOT")
            .ok()
            .filter(|root| DRIVE.is_match(root) && !root[3..].starts_with(['\\', '/']))
            .unwrap_or_else(|| "C:\\Windows".to_string());
        let run = crate::runtime_env::command("rundll32").args(["url.dll,FileProtocolHandler", url]).current_dir(root).stdin(Stdio::null()).output();
        super::opener_failure("rundll32", run)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin:/snap/bin:/run/current-system/sw/bin:/run/current-system/profile/bin";

    const DROPPED: [&str; 24] = [
        "CLAUDE_CODE_SANDBOXED", "IS_SANDBOX", "CLAUDE_CODE_BUBBLEWRAP", "SANDBOX_RUNTIME", "GIT_EXEC_PATH", "DEVELOPER_DIR",
        "GIT_TEXTDOMAINDIR", "LD_PRELOAD", "LD_LIBRARY_PATH", "LD_AUDIT", "GCONV_PATH", "NLSPATH", "LOCPATH", "PSMODULEPATH",
        "ELECTRON_RUN_AS_NODE", "CLAUDE_CODE_SHELL_PREFIX", "CLAUDE_CODE_ATTRIBUTION_PROJECT", "CLAUDE_PROJECT_UUID",
        "CLAUDE_CODE_SPEND_PROJECT", "CLAUDE_CODE_SPEND_TAGS", "OLDPWD", "AI_AGENT", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_SIMPLE",
    ];

    fn root_owned_fixed(dir: &str) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::symlink_metadata(dir) else { return false };
        let Ok(path) = std::ffi::CString::new(dir) else { return false };
        // SAFETY: `path` is a valid NUL-terminated string; access only reads it.
        meta.uid() == 0 && meta.is_dir() && unsafe { libc::access(path.as_ptr(), libc::W_OK) } != 0
    }

    fn path_env() -> String {
        let mut dirs: Vec<&str> = Vec::new();
        if root_owned_fixed("/usr/local") {
            dirs.extend(["/usr/local/sbin", "/usr/local/bin"].into_iter().filter(|dir| root_owned_fixed(dir)));
        }
        dirs.push(SYSTEM_PATH);
        dirs.join(":")
    }

    fn system_program(name: &str) -> Option<PathBuf> {
        SYSTEM_PATH.split(':').map(|dir| Path::new(dir).join(name)).find(|path| path.is_file())
    }

    fn command(program: &Path) -> Command {
        let mut command = crate::platform::command(program);
        command.current_dir("/").stdin(Stdio::null());
        for name in DROPPED {
            command.env_remove(name);
        }
        command.env("PATH", path_env());
        command
    }

    pub(super) fn registered() -> bool {
        let Some(xdg_mime) = system_program("xdg-mime") else { return false };
        let Ok(mut child) = command(&xdg_mime).args(["query", "default", "x-scheme-handler/claude"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
            return false;
        };
        let Some(status) = wait_for(&mut child, Duration::from_millis(5000)) else {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        };
        let mut out = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
        }
        status.success() && !out.trim().is_empty()
    }

    fn wait_for(child: &mut std::process::Child, limit: Duration) -> Option<std::process::ExitStatus> {
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(20)),
                _ => return None,
            }
        }
    }

    pub(super) fn open(url: &str) -> Result<(), String> {
        let (Some(setsid), Some(xdg_open)) = (system_program("setsid"), system_program("xdg-open")) else {
            return Err("`setsid` or `xdg-open` is not in a system folder".into());
        };
        let mut child = command(&setsid).arg(&xdg_open).arg(url).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|error| {
            let tail = super::detail_text(&error.to_string()).trim_end_matches('.').to_string();
            if tail.is_empty() { "`xdg-open` failed".to_string() } else { format!("`xdg-open` failed: {tail}") }
        })?;
        let Some(status) = wait_for(&mut child, Duration::from_millis(3000)) else { return Ok(()) };
        if status.success() {
            return Ok(());
        }
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
        }
        let head = match status.code() {
            Some(code) => format!("`xdg-open` exited {code}"),
            None => "`xdg-open` failed".to_string(),
        };
        let tail = super::detail_text(stderr.trim()).trim_end_matches('.').to_string();
        Err(if tail.is_empty() { head } else { format!("{head}: {tail}") })
    }
}

const SIGN_IN: &str = "--desktop requires signing in with a Claude account.";

fn linux_desktop(set: impl Fn(&str) -> bool, dockerenv: bool) -> bool {
    (set("DISPLAY") || set("WAYLAND_DISPLAY"))
        && !(set("SSH_CONNECTION") || set("SSH_CLIENT") || set("SSH_TTY"))
        && crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() != Ok("bg")
        && !dockerenv
}

pub fn available() -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        return true;
    }
    let set = |name: &str| crate::runtime_env::var_os(name).is_some_and(|value| !value.is_empty());
    crate::platform::platform() == crate::platform::Platform::Linux && linux_desktop(set, Path::new("/.dockerenv").exists())
}

fn pinned_login_method() -> Option<String> {
    if crate::managed_settings::gateway_login() {
        return Some("gateway".into());
    }
    crate::config::merged_setting("forceLoginMethod").and_then(|value| value.as_str().map(str::to_string)).filter(|method| method != "gateway")
}

fn api_key_helper() -> bool {
    crate::config::merged_setting("apiKeyHelper").is_some_and(|value| value.as_str().is_some_and(|text| !text.is_empty()))
}

pub fn api_account_session() -> bool {
    if crate::config::growthbook_feature("tengu_wild_balloon") != Some(serde_json::Value::Bool(true)) {
        return false;
    }
    let helper = api_key_helper();
    let credential = crate::oauth::api_key_source(helper) != "none"
        || crate::runtime_env::var("ANTHROPIC_AUTH_TOKEN").is_ok_and(|token| !token.trim().is_empty())
        || crate::oauth::profile_token(helper).is_some()
        || crate::wif::active(helper).is_some();
    crate::tips::provider() == "firstParty"
        && !crate::oauth::claude_ai_inference_session()
        && crate::tips::first_party_base_url()
        && credential
        && pinned_login_method().is_none_or(|method| method == "console")
}

fn route_refusal(prefix: &str, feature: &str, provider: &str, mantle_beside: bool) -> Option<String> {
    let variable = |provider: &str| match provider {
        "bedrock" => "CLAUDE_CODE_USE_BEDROCK",
        "foundry" => "CLAUDE_CODE_USE_FOUNDRY",
        "anthropicAws" => "CLAUDE_CODE_USE_ANTHROPIC_AWS",
        "anthropicGoogleCloud" => "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
        "mantle" => "CLAUDE_CODE_USE_MANTLE",
        _ => "CLAUDE_CODE_USE_VERTEX",
    };
    let label = crate::command_availability::provider_label;
    Some(match provider {
        "firstParty" => return None,
        "gateway" => format!("{prefix} This session uses a {}, which does not support {feature}.", label("gateway")),
        "bedrock" if mantle_beside => format!(
            "{prefix} {} and {} are set, so this session is using {} + {} \u{2014} unset them (or run in a shell without them) to use {feature}.",
            variable("bedrock"),
            variable("mantle"),
            label("bedrock"),
            label("mantle"),
        ),
        other => format!("{prefix} {} is set, so this session is using {} \u{2014} unset it (or run in a shell without it) to use {feature}.", variable(other), label(other)),
    })
}

fn console_pin_refusal(source: &str, file: Option<&str>) -> String {
    if source == "policySettings" {
        return format!("{SIGN_IN} Managed settings set forceLoginMethod to console, so signing in gives an Anthropic Console account, not a Claude account. Ask your administrator to change it.");
    }
    let place = file.map_or_else(|| "your settings".to_string(), shown);
    format!("{SIGN_IN} forceLoginMethod is set to console in {place}, so signing in gives an Anthropic Console account, not a Claude account. Remove that setting, then run `claude auth login` to sign in with a Claude account.")
}

fn settings_file(source: &str, cwd: &Path) -> Option<String> {
    let path = match source {
        "userSettings" => config::config_dir().join("settings.json"),
        "projectSettings" => cwd.join(".claude").join("settings.json"),
        "localSettings" => config::local_settings_file(cwd),
        _ => return None,
    };
    Some(path.display().to_string())
}

pub(crate) fn claude_ai_auth_possible(helper: bool) -> bool {
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.trim().is_empty());
    if crate::tips::provider() != "firstParty" {
        return false;
    }
    if set("ANTHROPIC_UNIX_SOCKET") {
        return set("CLAUDE_CODE_OAUTH_TOKEN");
    }
    if crate::oauth::profile_token(helper).is_some() || crate::wif::active(helper).is_some() {
        return false;
    }
    !(set("ANTHROPIC_AUTH_TOKEN") || set("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR") || helper || crate::oauth::api_key_source(helper) == "ANTHROPIC_API_KEY")
}

fn sign_in_refusal(cwd: &Path) -> Option<String> {
    if crate::oauth::claude_ai_inference_session() {
        return None;
    }
    let pinned = pinned_login_method();
    let provider = crate::tips::provider();
    let mantle = provider == "bedrock" && crate::env_registry::env_bool("CLAUDE_CODE_USE_MANTLE");
    if let Some(route) = route_refusal(SIGN_IN, "--desktop", provider, mantle) {
        let restored = crate::gateway_signin::restore::last().restored_from_store;
        return Some(if restored && pinned.as_deref().is_none_or(|method| method == "claudeai") {
            format!("{route} Run `claude auth login` to sign in with a Claude account, which replaces your Cloud gateway sign-in.")
        } else {
            route
        });
    }
    let stored = crate::oauth::load().is_some_and(|stored| crate::oauth::inference_scope(&stored.scopes) && !stored.access_token.is_empty());
    if pinned.as_deref() == Some("console") && !stored {
        let source = config::setting_by_source("forceLoginMethod").pop().map(|(source, _)| source).unwrap_or_default();
        return Some(console_pin_refusal(&source, settings_file(&source, cwd).as_deref()));
    }
    if !claude_ai_auth_possible(api_key_helper()) {
        return Some(crate::oauth::api_auth_reason(SIGN_IN, "to use --desktop."));
    }
    Some(format!("{SIGN_IN} Run `claude auth login` to sign in."))
}

fn api_account_refusal(continue_session: bool, resume: &str) -> String {
    let command = if continue_session {
        "--continue".to_string()
    } else if uuid(resume) {
        format!("--resume {resume}")
    } else {
        "--resume".to_string()
    };
    format!("API account sessions go through /desktop. Run `claude {command}`, then /desktop.")
}

fn shown(text: &str) -> String {
    crate::mods::dev_mods::escape_shown(text)
        .chars()
        .map(|c| {
            let code = c as u32;
            let hidden = matches!(code, 0x00..=0x1f | 0x7f..=0x9f | 0x061c | 0x2028 | 0x2029 | 0x202a..=0x202e | 0x2066..=0x2069 | 0xe000..=0xf8ff | 0xf0000..=0xffffd | 0x100000..=0x10fffd);
            if hidden { '\u{fffd}' } else { c }
        })
        .collect()
}

pub(crate) fn registry_unreadable(dir: &Path) -> bool {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => return error.kind() != std::io::ErrorKind::NotFound,
    };
    let parses = |path: &Path| match std::fs::read(path) {
        Ok(bytes) => Some(serde_json::from_slice::<serde_json::Value>(&bytes).is_ok()),
        Err(_) => None,
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".json")) else { return false };
        let Ok(pid) = stem.parse::<i64>() else { return false };
        if stem.is_empty() || !stem.bytes().all(|byte| byte.is_ascii_digit()) || pid.to_string() != stem {
            return false;
        }
        let path = entry.path();
        if parses(&path) != Some(false) || !pid_alive(pid) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
        if parses(&path) != Some(false) {
            return false;
        }
        let modified = std::fs::metadata(&path).and_then(|meta| meta.modified()).ok();
        match (modified, process_started(pid)) {
            (Some(modified), Some(started)) if started > modified + std::time::Duration::from_millis(2000) => false,
            (_, None) if !pid_alive(pid) => false,
            _ => true,
        }
    })
}

fn pid_alive(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    // SAFETY: signal 0 sends nothing; it only asks whether the pid exists.
    #[cfg(unix)]
    return pid > 1 && unsafe { libc::kill(pid, 0) } == 0;
    #[cfg(not(unix))]
    return pid > 1 && crate::platform::process_exists(pid);
}

fn process_started(pid: i64) -> Option<std::time::SystemTime> {
    let output = crate::platform::command("/bin/ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || text.trim().is_empty() {
        return None;
    }
    let started = chrono::NaiveDateTime::parse_from_str(text.trim(), "%a %b %e %H:%M:%S %Y").ok()?.and_utc();
    std::time::SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_millis(u64::try_from(started.timestamp_millis()).ok()?))
}

pub fn run(request: &Request) -> i32 {
    if request.non_interactive {
        return refuse("--desktop opens the Claude Desktop app and can't run non-interactively (`--print`, `--sdk-url`, `--init-only`, or redirected output).");
    }
    let args: Vec<String> = crate::argv::args().skip(1).collect();
    let mut conflicts: Vec<String> = supplied_options(&args)
        .into_iter()
        .filter(|(key, _)| !COMBINABLE.contains(&key.as_str()))
        .map(|(_, flag)| format!("`{flag}`"))
        .collect();
    if let Some(last) = conflicts.pop() {
        let list = if conflicts.is_empty() { last } else { format!("{} or {last}", conflicts.join(", ")) };
        return refuse(&format!("--desktop only opens the Claude Desktop app; it can't be combined with {list}."));
    }
    let restricted = [
        ("CLAUDE_CODE_RESTRICTED", "a restricted session: CLAUDE_CODE_RESTRICTED"),
        ("CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG", "a session that restricts your own Claude Code files: CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG"),
        ("CLAUDE_CODE_SAFE_MODE", "safe mode: CLAUDE_CODE_SAFE_MODE"),
        ("CLAUDE_CODE_SIMPLE", "bare mode: CLAUDE_CODE_SIMPLE"),
    ]
    .into_iter()
    .find(|(name, _)| launch_truthy(name));
    if let Some((_, what)) = restricted {
        return refuse(&format!("--desktop can't open the Claude Desktop app from {what} wouldn't apply to the session the app starts."));
    }
    if !request.prompt.is_empty() {
        return refuse("--desktop doesn't take a prompt yet. Run `claude --desktop`, then type it in the app.");
    }
    if request.piped_stdin {
        return refuse("--desktop doesn't take piped or redirected input yet. Run `claude --desktop` on its own, then type in the app.");
    }
    if !available() {
        return refuse("--desktop isn't available here. Run it on macOS, Windows, or in a terminal on a Linux desktop (not WSL, Docker, or SSH).");
    }
    let api_account = api_account_session();
    if api_account && (request.continue_session || request.resume.is_some()) {
        return refuse(&api_account_refusal(request.continue_session, request.resume.unwrap_or_default()));
    }
    if !api_account {
        if let Some(message) = sign_in_refusal(request.cwd) {
            return refuse(&message);
        }
    }
    let mut path: Option<PathBuf> = None;
    let mut listed = None;
    let target = if request.continue_session {
        match newest_session(request.cwd) {
            Ok((id, found)) => {
                listed = crate::session_owner::listed_owner(&found);
                path = Some(found);
                Target::Resume(id)
            }
            Err(message) => return refuse(&message),
        }
    } else if let Some(resume) = request.resume {
        if resume.is_empty() {
            return refuse("`--desktop --resume` needs a session ID. Pass one, or use `--desktop --continue` for the most recent session in this directory.");
        }
        if !uuid(resume) {
            return refuse(&format!("`--desktop --resume` takes a session ID, not a name or path. {PICK_HINT}"));
        }
        path = transcript_path(resume, request.cwd);
        if path.is_none() && crate::agentview::session_holders(resume).is_empty() {
            return refuse(&format!("No session found with ID {resume}. {PICK_HINT}"));
        }
        Target::Resume(resume.to_string())
    } else {
        Target::NewSession(request.cwd.display().to_string())
    };
    if let Target::Resume(id) = &target {
        if registry_unreadable(&config::config_dir().join("sessions")) {
            return refuse("Couldn't check whether that session is in use. Try again.");
        }
        if let Some(message) = holder_refusal(id) {
            return refuse(&message);
        }
        if let Some(message) = organization_mark(id, path.as_deref(), listed.as_ref()) {
            return refuse(&message);
        }
    }
    if let Err(message) = open_in_desktop(&target) {
        return refuse(&message);
    }
    match &target {
        Target::Resume(id) => println!("Opening session {id} in Claude Desktop"),
        Target::NewSession(folder) => println!("Opening {} in Claude Desktop", shown(folder)),
    }
    if api_account {
        println!("The app uses its own sign-in. To stay on API billing, sign in there with your Claude API account.");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_opens_the_folder_before_the_first_message() {
        let cwd = Path::new("/work/project");
        assert!(matches!(session_target("id", cwd, None), Target::NewSession(folder) if folder == "/work/project"));
        assert!(matches!(session_target("id", cwd, Some(Path::new("id.jsonl"))), Target::Resume(id) if id == "id"));
    }

    #[test]
    fn a_linux_terminal_needs_a_display_and_no_ssh_or_docker() {
        let with = |names: &'static [&'static str]| move |name: &str| names.iter().any(|set| *set == name);
        assert!(linux_desktop(with(&["DISPLAY"]), false));
        assert!(linux_desktop(with(&["WAYLAND_DISPLAY"]), false));
        assert!(!linux_desktop(with(&[]), false), "no display");
        for ssh in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            assert!(!linux_desktop(|name: &str| name == "DISPLAY" || name == ssh, false), "{ssh}");
        }
        assert!(!linux_desktop(with(&["DISPLAY"]), true), "inside Docker");
    }

    #[test]
    fn a_session_off_the_first_party_route_names_its_variable() {
        assert_eq!(route_refusal(SIGN_IN, "--desktop", "firstParty", false), None);
        assert_eq!(
            route_refusal(SIGN_IN, "--desktop", "gateway", false).unwrap(),
            "--desktop requires signing in with a Claude account. This session uses a Cloud gateway, which does not support --desktop."
        );
        assert_eq!(
            route_refusal(SIGN_IN, "--desktop", "vertex", false).unwrap(),
            "--desktop requires signing in with a Claude account. CLAUDE_CODE_USE_VERTEX is set, so this session is using Google Vertex AI \u{2014} unset it (or run in a shell without it) to use --desktop."
        );
        assert_eq!(
            route_refusal(SIGN_IN, "--desktop", "bedrock", true).unwrap(),
            "--desktop requires signing in with a Claude account. CLAUDE_CODE_USE_BEDROCK and CLAUDE_CODE_USE_MANTLE are set, so this session is using Amazon Bedrock + Amazon Bedrock (Mantle) \u{2014} unset them (or run in a shell without them) to use --desktop."
        );
    }

    #[test]
    fn a_console_pin_names_where_it_is_set() {
        assert_eq!(
            console_pin_refusal("policySettings", None),
            "--desktop requires signing in with a Claude account. Managed settings set forceLoginMethod to console, so signing in gives an Anthropic Console account, not a Claude account. Ask your administrator to change it."
        );
        assert_eq!(
            console_pin_refusal("projectSettings", Some("/work/.claude/settings.json")),
            "--desktop requires signing in with a Claude account. forceLoginMethod is set to console in /work/.claude/settings.json, so signing in gives an Anthropic Console account, not a Claude account. Remove that setting, then run `claude auth login` to sign in with a Claude account."
        );
        assert!(console_pin_refusal("pluginSettings", None).contains("set to console in your settings,"));
        let (work, expected) = if cfg!(windows) { (r"C:\work", r"C:\work\.claude\settings.json") } else { ("/work", "/work/.claude/settings.json") };
        assert_eq!(settings_file("projectSettings", Path::new(work)).as_deref(), Some(expected));
        assert_eq!(settings_file("policySettings", Path::new(work)), None);
    }

    #[test]
    fn an_api_account_continues_through_slash_desktop() {
        assert_eq!(api_account_refusal(true, ""), "API account sessions go through /desktop. Run `claude --continue`, then /desktop.");
        let id = "0b7c43a4-58a1-4f43-9d8f-9b6e2a7c1d20";
        assert_eq!(api_account_refusal(false, id), format!("API account sessions go through /desktop. Run `claude --resume {id}`, then /desktop."));
        assert_eq!(api_account_refusal(false, "my-session"), "API account sessions go through /desktop. Run `claude --resume`, then /desktop.");
        assert_eq!(api_account_refusal(false, ""), "API account sessions go through /desktop. Run `claude --resume`, then /desktop.");
    }

    #[test]
    fn a_folder_is_shown_without_its_hidden_characters() {
        assert_eq!(shown("/work/a\u{1b}[31mb"), "/work/a\u{fffd}[31mb");
        assert_eq!(shown("/work/\u{202e}txt.exe"), "/work/<U+202E>txt.exe");
        assert_eq!(shown("/work/a\u{200b}b <u+0041> \u{e000}"), "/work/a<U+200B>b <U+003C>u+0041> \u{fffd}");
        assert_eq!(shown("/work/caf\u{e9} \u{1f600}"), "/work/caf\u{e9} \u{1f600}");
    }

    #[test]
    fn a_torn_record_of_a_live_session_leaves_the_registry_unreadable() {
        let dir = std::env::temp_dir().join(format!("desktop-registry-{}", uuid::Uuid::new_v4()));
        assert!(!registry_unreadable(&dir), "no registry yet");
        std::fs::create_dir_all(&dir).unwrap();
        let own = dir.join(format!("{}.json", std::process::id()));
        std::fs::write(&own, r#"{"pid":1,"kind":"interactive"}"#).unwrap();
        std::fs::write(dir.join("1.json"), "{").unwrap();
        std::fs::write(dir.join(format!("0{}.json", std::process::id())), "{").unwrap();
        assert!(!registry_unreadable(&dir), "whole records, pid 1 and a non-canonical name are not read as torn");
        std::fs::write(&own, r#"{"pid":"#).unwrap();
        assert!(registry_unreadable(&dir), "this live process's record does not parse");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
