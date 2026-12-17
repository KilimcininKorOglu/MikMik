use std::io::IsTerminal;
use std::path::Path;

use regex::Regex;
use std::sync::LazyLock;

use crate::config;
use crate::console::cli_error;

const GATE_COMMAND_WORD: &str = "tengu_joyful_flamingo";
const GATE_BARE_WORD: &str = "tengu_greedy_globe";
const GATE_CODE_WORD: &str = "tengu_deep_marble";
const GATE_SLASH: &str = "tengu_lazy_locket";
const GATE_DEBUG_SLASH: &str = "tengu_tidy_sparrow";
const GATE_TOOL_LIST: &str = "tengu_crispy_fairy";
const GATE_INTERACTIVE_FLAG: &str = "tengu_fizzy_heron";

const EXTRA_COMMAND_WORDS: &[&str] = &[
    "attach", "logs", "stop", "kill", "respawn", "rm", "daemon", "remote", "sync", "bridge", "self-hosted-runner",
    "self-hosted-agent-proxy",
];

const COMMAND_HINTS: &[(&str, &str)] = &[
    ("help", "For help, run claude --help"),
    ("version", "For the version, run claude --version"),
    ("login", "To log in, run claude auth login"),
    ("logout", "To log out, run claude auth logout"),
    ("status", "To see whether you are logged in, run claude auth status"),
    ("config", "To see or change settings, run claude at a terminal and type /config, or open your settings files"),
    ("migrate-installer", "To move to the native installer, run claude install"),
];

const EXIT_ZERO_WORDS: &[&str] = &["config", "migrate-installer"];

const CODE_WORD: &str = "code";
const CODE_HINT: &str = "To run a command, put it right after claude, without \"code\", as in claude mcp list";

fn hint_for(word: &str) -> Option<&'static str> {
    COMMAND_HINTS.iter().find(|(name, _)| *name == word).map(|(_, hint)| *hint)
}

fn is_option(arg: &str) -> bool {
    arg.chars().count() > 1 && arg.starts_with('-')
}

fn option_end(args: &[String], index: usize) -> usize {
    crate::prescan_option_end(args, index)
}

fn takes_value(arg: &str) -> bool {
    crate::PRESCAN_VALUE_OPTIONS.contains(&arg) || crate::PRESCAN_OPTIONAL_VALUE_OPTIONS.contains(&arg)
}

fn split_shorts(arg: &str) -> Vec<String> {
    let letters: Vec<char> = arg.chars().skip(1).collect();
    if !arg.starts_with('-') || letters.len() < 2 || !letters.iter().all(char::is_ascii_alphabetic) {
        return vec![arg.to_string()];
    }
    let flags: Vec<String> = letters.iter().map(|c| format!("-{c}")).collect();
    match flags.iter().position(|flag| takes_value(flag)) {
        Some(at) if at + 1 != flags.len() => {
            let rest: String = letters[at..].iter().collect::<String>()[1..].to_string();
            let mut out = flags[..at].to_vec();
            out.push(format!("{}={rest}", flags[at]));
            out
        }
        _ => flags,
    }
}

fn normalized(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut t = 0;
    while t < args.len() {
        let head = split_shorts(&args[t]);
        let rest = &args[t + 1..];
        let mut probe = vec![head.last().cloned().unwrap_or_default()];
        probe.extend(rest.iter().cloned());
        let consumed = option_end(&probe, 0);
        out.extend(head);
        out.extend(rest[..consumed.min(rest.len())].iter().cloned());
        t += consumed + 1;
    }
    out
}

fn find_arg(args: &[String], pred: impl Fn(&str) -> bool) -> Option<usize> {
    let mut t = 0;
    while t < args.len() {
        if args[t] == "--" {
            break;
        }
        if pred(&args[t]) {
            return Some(t);
        }
        t = option_end(args, t) + 1;
    }
    None
}

fn has_flag(args: &[String], name: &str) -> bool {
    find_arg(args, |arg| arg == name).is_some()
}

fn option_value(name: &str, args: &[String]) -> Option<String> {
    let mut found = None;
    let mut r = 0;
    while r < args.len() {
        let arg = &args[r];
        if arg == "--" {
            break;
        }
        if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
            found = Some(value.to_string());
            r += 1;
            continue;
        }
        if arg == name && r + 1 < args.len() {
            found = Some(args[r + 1].clone());
            r += 2;
            continue;
        }
        r = option_end(args, r) + 1;
    }
    found
}

fn is_print_launch(args: &[String]) -> bool {
    has_flag(args, "-p")
        || has_flag(args, "--print")
        || has_flag(args, "--init-only")
        || find_arg(args, |arg| arg.starts_with("--sdk-url")).is_some()
}

pub(crate) fn piped_launch(args: &[String]) -> bool {
    let n = normalized(args);
    !(std::io::stdout().is_terminal()
        || is_print_launch(&n)
        || option_value("--input-format", &n).as_deref() == Some("stream-json")
        || option_value("--output-format", &n).as_deref() == Some("stream-json"))
}

struct TakenWord {
    flag: String,
    word: String,
}

fn taken_words(args: &[String]) -> Vec<TakenWord> {
    if !piped_launch(args) {
        return Vec::new();
    }
    let n = normalized(args);
    let mut out = Vec::new();
    let mut r = 0;
    while r < n.len() {
        let arg = &n[r];
        if arg == "--" || !is_option(arg) {
            break;
        }
        let variadic = crate::PRESCAN_VARIADIC_OPTIONS.contains(&arg.as_str());
        if crate::PRESCAN_OPTIONAL_VALUE_OPTIONS.contains(&arg.as_str()) || variadic {
            let from = r + if variadic { 2 } else { 1 };
            let to = (option_end(&n, r) + 1).min(n.len());
            for word in n.iter().take(to).skip(from) {
                out.push(TakenWord { flag: arg.clone(), word: word.clone() });
            }
        }
        r = option_end(&n, r) + 1;
    }
    out
}

static ATTACHED_DEBUG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^-d=?([a-zA-Z][a-zA-Z-]*|/.+)$").unwrap());

fn attached_debug_words(args: &[String]) -> Vec<String> {
    if !piped_launch(args) {
        return Vec::new();
    }
    let n = normalized(args);
    let mut out = Vec::new();
    let mut r = 0;
    while r < n.len() {
        let arg = &n[r];
        if arg == "--" || !is_option(arg) {
            break;
        }
        if let Some(found) = ATTACHED_DEBUG.captures(arg) {
            out.push(found[1].to_string());
        }
        r = option_end(&n, r) + 1;
    }
    out
}

fn debug_words(args: &[String]) -> Vec<String> {
    taken_words(args).into_iter().filter(|t| t.flag == "--debug" || t.flag == "-d").map(|t| t.word).collect()
}

fn root_commands() -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in crate::bundled_assets::HELP.lines().skip_while(|line| !line.starts_with("Commands:")).skip(1) {
        let Some(rest) = line.strip_prefix("  ") else { break };
        if rest.starts_with(' ') {
            continue;
        }
        let head = rest.split("  ").next().unwrap_or("");
        let head = head.split(" [").next().unwrap_or(head);
        let head = head.split(" <").next().unwrap_or(head);
        for name in head.split('|') {
            let name = name.trim();
            if !name.is_empty() && name != "help" {
                names.push(name.to_string());
            }
        }
    }
    names
}

fn known_command(word: &str) -> bool {
    EXTRA_COMMAND_WORDS.contains(&word)
        || crate::SUBCOMMANDS.contains(&word)
        || matches!(word, "remote-control" | "rc")
        || root_commands().iter().any(|name| name == word)
}

fn nearest_command(word: &str) -> Option<String> {
    if !word.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) || !word.chars().all(|c| c.is_ascii_alphabetic() || c == '-') {
        return None;
    }
    let names = root_commands();
    let lower = word.to_ascii_lowercase();
    if lower != word && names.contains(&lower) {
        return Some(lower);
    }
    crate::suggest_similar(&lower, &names).into_iter().next()
}

const FIRST_TRUST_REASON: &str = "this folder isn't trusted, so no prompt could ask you to trust it";
const CONFIG_UNREADABLE_REASON: &str = "Claude Code couldn't read its config, so it can't tell whether this folder is trusted";

fn untrusted_reason(gate: &str, cwd: &Path) -> Option<&'static str> {
    if crate::config_guard::enable().is_err() {
        return Some(CONFIG_UNREADABLE_REASON);
    }
    let sandboxed = crate::env_registry::env_bool("CLAUDE_CODE_SANDBOXED");
    if sandboxed || config::project_trusted(cwd) || !config::growthbook_gate(gate) {
        return None;
    }
    Some(FIRST_TRUST_REASON)
}

fn fail(message: &str, code: i32) -> ! {
    cli_error!("{message}");
    std::process::exit(code)
}

pub(crate) struct Launch<'a> {
    pub tail: &'a [String],
    pub args: &'a [String],
    pub resume: bool,
    pub resume_bare: bool,
    pub continue_session: bool,
    pub cwd: &'a Path,
}

struct WordInLaunch {
    word: String,
    instead: String,
    exit_code: i32,
}

fn word_in_launch(launch: &Launch) -> Option<WordInLaunch> {
    let code_form = launch.args.len() > 1 && launch.args[0].eq_ignore_ascii_case(CODE_WORD);
    if !piped_launch(launch.tail) || (!code_form && (launch.continue_session || launch.resume)) {
        return None;
    }
    let candidates: Vec<String> = if launch.args.is_empty() { debug_words(launch.tail) } else { launch.args[..1].to_vec() };
    for candidate in &candidates {
        let word = candidate.to_lowercase();
        if let Some(hint) = hint_for(&word) {
            let exit_code = i32::from(!EXIT_ZERO_WORDS.contains(&word.as_str()));
            return Some(WordInLaunch { word, instead: hint.to_string(), exit_code });
        }
    }
    candidates
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(CODE_WORD))
        .then(|| WordInLaunch { word: CODE_WORD.to_string(), instead: CODE_HINT.to_string(), exit_code: 1 })
}

fn debug_took_word(launch: &Launch) -> Option<WordInLaunch> {
    if !piped_launch(launch.tail) || launch.continue_session || launch.resume {
        return None;
    }
    let mut words: Vec<(String, bool)> = debug_words(launch.tail).into_iter().map(|word| (word, false)).collect();
    words.extend(attached_debug_words(launch.tail).into_iter().map(|word| (word, true)));
    for (value, attached) in words {
        let lower = value.to_lowercase();
        let hint = if lower == CODE_WORD { Some(CODE_HINT) } else { hint_for(&lower) };
        let known = known_command(&value);
        if !attached && (known || hint.is_some() && launch.args.is_empty()) {
            continue;
        }
        if attached && value.chars().count() < 3 && !known {
            continue;
        }
        let command = if known { Some(value.clone()) } else { nearest_command(&value) };
        let guidance = hint
            .map(str::to_string)
            .or_else(|| command.map(|name| format!("If you meant the {name} command, run claude {name}")));
        if let Some(guidance) = guidance {
            let flag = if attached { "-d" } else { "--debug" };
            return Some(WordInLaunch {
                word: if attached { format!("-d{value}") } else { value.clone() },
                instead: format!(
                    "{flag} took {value} as its value. {guidance}. If you trust this folder and meant a debug filter, write --debug={value}, which runs the folder's hooks and settings"
                ),
                exit_code: 1,
            });
        }
    }
    None
}

fn slash_prompt(launch: &Launch) -> Option<String> {
    if !piped_launch(launch.tail) {
        return None;
    }
    let candidates: Vec<String> = if launch.args.is_empty() { debug_words(launch.tail) } else { launch.args[..1].to_vec() };
    candidates.into_iter().find(|word| word.starts_with('/'))
}

fn slash_debug_words(launch: &Launch) -> Vec<String> {
    if launch.continue_session || launch.resume {
        return Vec::new();
    }
    let typed = slash_prompt(launch);
    let mut words = debug_words(launch.tail);
    words.extend(attached_debug_words(launch.tail));
    words.into_iter().filter(|word| word.starts_with('/') && Some(word) != typed.as_ref()).collect()
}

fn refuse_command_taken_as_value(taken: &TakenWord, cwd: &Path) {
    let Some(reason) = untrusted_reason(GATE_COMMAND_WORD, cwd) else { return };
    let TakenWord { flag, word } = taken;
    let fix = if (flag == "--debug" || flag == "-d") && !EXTRA_COMMAND_WORDS.contains(&word.as_str()) {
        format!("write --debug= in place of {flag}")
    } else {
        format!("start the line with \"claude {word}\" and leave {flag} out")
    };
    fail(
        &format!(
            "{flag} took \"{word}\" as its value, so this line would start a session, not run that command. It stopped here because output isn't going to a terminal and {reason}. Nothing from this folder ran.\nTo run the command, {fix}. To start a session, run this at a terminal and accept the trust prompt, or, if you trust this folder, add -p and a prompt: -p runs its hooks and settings."
        ),
        1,
    );
}

fn refuse_word_in_launch(found: &WordInLaunch, gate: &str, cwd: &Path) {
    let Some(reason) = untrusted_reason(gate, cwd) else { return };
    fail(
        &format!(
            "\"{}\" isn't a Claude Code command, so this would have started a session. Claude Code stopped because output isn't going to a terminal and {reason}. Nothing from this folder ran.\n{}. To start a session, run this at a terminal. If you trust this folder, add -p and a prompt instead: -p runs the folder's hooks and settings.",
            found.word, found.instead
        ),
        found.exit_code,
    );
}

fn refuse_slash_command(typed: &str, gate: &str, hint: &str, cwd: &Path) {
    let Some(reason) = untrusted_reason(gate, cwd) else { return };
    let name = typed.trim_start_matches('/').split_whitespace().next().unwrap_or("");
    if !crate::commands::headless_refused(name) {
        return;
    }
    let instead = hint_for(name).map_or_else(|| format!("Run claude /{name} at a terminal with output not redirected"), str::to_string);
    fail(
        &format!(
            "/{name} isn't available in this launch. Claude Code stopped because output isn't going to a terminal and {reason}. Nothing from this folder ran.\n{instead}. {hint}."
        ),
        1,
    );
}

fn refuse_interactive_flag(flag: &str, cwd: &Path) {
    let Some(reason) = untrusted_reason(GATE_INTERACTIVE_FLAG, cwd) else { return };
    const TRUST: &str = "run this at a terminal and accept the trust prompt";
    const OR_P: &str = "Or, if you trust this folder, add -p and a prompt: -p runs this folder's hooks and settings.";
    let hint = match flag {
        "--resume" => format!("To pick a session, {TRUST}. Or, if you trust this folder, give the session's ID and add -p: claude -p --resume <session id> \"<prompt>\". -p runs this folder's hooks and settings."),
        "--teleport" => format!("To pick a session, {TRUST}."),
        "--from-pr" => format!("To resume a session from a pull request, {TRUST}. {OR_P}"),
        _ => format!("To use Remote Control, run this or `claude remote-control` at a terminal and accept the trust prompt. {OR_P}"),
    };
    fail(
        &format!(
            "{flag} starts an interactive session. It stopped here because output isn't going to a terminal and {reason}. Nothing from this folder ran.\n{hint}"
        ),
        1,
    );
}

fn flag_given(tail: &[String], name: &str) -> Option<Option<String>> {
    let n = normalized(tail);
    let at = find_arg(&n, |arg| arg == name || arg.strip_prefix(name).is_some_and(|rest| rest.starts_with('=')))?;
    if let Some(value) = n[at].strip_prefix(&format!("{name}=")) {
        return Some(Some(value.to_string()));
    }
    Some(n.get(at + 1).filter(|next| !is_option(next)).cloned())
}

pub(crate) fn launch_guards(launch: &Launch) {
    if let Some(taken) = taken_words(launch.tail).into_iter().find(|taken| known_command(&taken.word)) {
        refuse_command_taken_as_value(&taken, launch.cwd);
    }
    let given = |name: &str| flag_given(launch.tail, name);
    let interactive = if given("--remote-control").is_some() {
        Some("--remote-control")
    } else if given("--rc").is_some() {
        Some("--rc")
    } else if given("--from-pr").is_some() {
        Some("--from-pr")
    } else if given("--teleport").is_some_and(|value| value.is_none()) {
        Some("--teleport")
    } else if launch.resume_bare {
        Some("--resume")
    } else {
        None
    };
    if let Some(flag) = interactive.filter(|_| piped_launch(launch.tail)) {
        refuse_interactive_flag(flag, launch.cwd);
    }
    if let Some(found) = word_in_launch(launch) {
        let gate = if found.word == CODE_WORD { GATE_CODE_WORD } else { GATE_BARE_WORD };
        refuse_word_in_launch(&found, gate, launch.cwd);
    }
    if let Some(typed) = slash_prompt(launch) {
        refuse_slash_command(
            &typed,
            GATE_SLASH,
            "For a command of your own with this name, if you trust this folder, add -p, which runs the folder's hooks and settings",
            launch.cwd,
        );
    }
    if let Some(found) = debug_took_word(launch) {
        refuse_word_in_launch(&found, GATE_DEBUG_SLASH, launch.cwd);
    }
    for typed in slash_debug_words(launch) {
        refuse_slash_command(
            &typed,
            GATE_DEBUG_SLASH,
            "The debug option took that command as its value, so it would not run. To start a session, run this line at a terminal or, if you trust this folder, add -p and a prompt: -p runs the folder's hooks and settings",
            launch.cwd,
        );
    }
}

static HAS_SPACE_OR_NON_ASCII: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s\u{feff}]|[^\x00-\x7f]").unwrap());
static LOOKS_LIKE_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[.~{\\]|/[^\s/]*/|[A-Za-z0-9_]+:\S)").unwrap());
static LOOKS_LIKE_TOOL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)^!?(?:(?:[A-Z][A-Za-z0-9_]*|[A-Za-z0-9]*_[A-Za-z0-9_]*)(?:\*|\(.*\))?|\*)$").unwrap()
});
static PAREN_GROUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)\(.*\)").unwrap());

const TOOL_NAMES: &[&str] = &[
    crate::tools::read_app_message::NAME,
    "Poll", "Agent", "Artifact", "AskUserQuestion", "Bash", "ClaudeDesign", "CronCreate", "CronDelete", "CronList",
    "Edit", "EndConversation", "EnterPlanMode", "EnterWorktree", "ExitPlanMode", "ExitWorktree", "Glob", "Grep",
    "ListAgents", "ListMcpResourcesTool", "LSP", "Monitor", "NotebookEdit", "OfferChromeSetup", "PowerShell",
    "Projects", "propose_skills", "PushNotification", "Read", "ReadMcpResourceDirTool", "ReadMcpResourceTool",
    "ReadNotifications", "RemoteTrigger", "ReportFindings", "ScheduleWakeup", "SendFeedback", "SendMessage",
    "SendUserFile", "SendUserMessage", "SetGoal", "ShareOnboardingGuide", "ShowOnboardingRolePicker", "Skill",
    "SubagentHandback", "TaskCreate", "TaskGet", "TaskList", "TaskStop", "TaskUpdate", "TodoWrite", "ToolSearch",
    "WaitForMcpServers", "WebFetch", "WebSearch", "Workflow", "Write", "Task", "KillShell", "KillBash", "ListPeers",
    "Brief", "ListMcpResources", "ReadMcpResource", "ReadMcpResourceDir", "ProposeGoal", "Frame", "FrameRead",
    "TeamCreate", "TeamDelete", "SuggestBackgroundPR", "AutofixPr", "TaskOutput", "AgentOutputTool", "BashOutputTool",
    "AgentOutput", "BashOutput", "LS", "MultiEdit", "NotebookRead", "SlashCommand", "TodoRead", "StructuredOutput",
];

fn has_lowercase_word_start(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let separator = |c: char| c.is_whitespace() || c == '\u{feff}' || c == ',';
    let open = |at: usize| -> bool {
        match chars.get(at) {
            None => false,
            Some(c) if c.is_ascii_uppercase() || separator(*c) => false,
            Some(_) => !chars[at..].iter().collect::<String>().starts_with("mcp__"),
        }
    };
    open(0) || (0..chars.len()).any(|at| separator(chars[at]) && open(at + 1))
}

fn reads_as_prose(text: &str) -> bool {
    HAS_SPACE_OR_NON_ASCII.is_match(text)
        && !LOOKS_LIKE_PATH.is_match(text)
        && has_lowercase_word_start(&PAREN_GROUP.replace(text, ""))
}

fn split_tool_list(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut inside = false;
    for c in text.chars() {
        match c {
            '(' => {
                inside = true;
                current.push(c);
            }
            ')' => {
                inside = false;
                current.push(c);
            }
            ',' | ' ' if !inside => {
                if !current.trim().is_empty() {
                    out.push(current.trim().to_string());
                }
                current.clear();
            }
            _ => {
                if !current.is_empty() || !c.is_whitespace() {
                    current.push(c);
                }
            }
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_string());
    }
    out
}

struct Items {
    items: Vec<String>,
    spaced: bool,
    unclosed: bool,
}

fn split_items(text: &str) -> Items {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut spaced = false;
    for c in text.chars() {
        if depth == 0 && (c.is_whitespace() || c == '\u{feff}' || c == ',') {
            spaced |= c != ',';
            items.push(std::mem::take(&mut current));
            continue;
        }
        depth = (depth + i32::from(c == '(') - i32::from(c == ')')).max(0);
        current.push(c);
    }
    items.push(current);
    Items { items: items.into_iter().filter(|item| !item.is_empty()).collect(), spaced, unclosed: depth > 0 }
}

fn is_tool_name(text: &str) -> bool {
    let name = text.strip_prefix('!').unwrap_or(text);
    let name = name.split('(').next().unwrap_or(name);
    TOOL_NAMES.contains(&name) || name.starts_with("mcp__") || name.starts_with("preset:")
}

fn reads_as_prompt(value: &str) -> bool {
    let Items { items, spaced, unclosed } = split_items(value);
    let whole = split_tool_list(value);
    if (unclosed && whole.len() > 1 && whole.iter().any(|item| is_tool_name(item)))
        || items.iter().any(|item| split_tool_list(item).iter().skip(1).any(|part| is_tool_name(part)))
    {
        return true;
    }
    !items.iter().all(|item| is_tool_name(item))
        && (reads_as_prose(value)
            || spaced && items.len() > 1
            || items.iter().any(|item| is_tool_name(item))
                && items.iter().any(|item| {
                    !is_tool_name(item)
                        && !LOOKS_LIKE_TOOL.is_match(item)
                        && (HAS_SPACE_OR_NON_ASCII.is_match(item)
                            || LOOKS_LIKE_PATH.is_match(item)
                            || item.contains(['/', '?', '#']))
                }))
}

fn swallowed_by_tool_list(values: &[String]) -> Option<String> {
    let extra = values.get(1..).filter(|extra| !extra.is_empty())?;
    let odd = extra.len() > 1
        && extra
            .iter()
            .flat_map(|value| split_items(value).items)
            .any(|item| !is_tool_name(&item) && !LOOKS_LIKE_TOOL.is_match(&item));
    values.iter().rev().find(|value| reads_as_prompt(value)).cloned().or_else(|| odd.then(|| extra.join(" ")))
}

pub(crate) fn tool_list_swallows(option: &str, values: &[String]) -> bool {
    if !matches!(option, "--allowedTools" | "--allowed-tools" | "--tools") {
        return false;
    }
    let values: Vec<String> = values.iter().map(|value| value.trim().to_string()).collect();
    swallowed_by_tool_list(&values).is_some()
}

fn display_value(text: &str, max: usize) -> String {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if bun_width::width(&cleaned) <= max {
        return cleaned;
    }
    let mut out = String::new();
    let mut used = 0;
    for cluster in bun_width::graphemes::graphemes(&cleaned) {
        let width = bun_width::width(cluster);
        if used + width > max.saturating_sub(1) {
            break;
        }
        used += width;
        out.push_str(cluster);
    }
    out.push('\u{2026}');
    out
}

pub(crate) fn tool_list_swallowed_prompt(tail: &[String]) -> Option<String> {
    if !config::growthbook_gate(GATE_TOOL_LIST) {
        return None;
    }
    let args = normalized(tail);
    if first_positional(&args).is_some() {
        return None;
    }
    let mut n = 0;
    while n < args.len() {
        let option = args[n].as_str();
        let end = option_end(&args, n);
        let values: Vec<String> = args[n + 1..=end.min(args.len() - 1)].iter().map(|v| v.trim().to_string()).collect();
        let swallowed = if matches!(option, "--allowedTools" | "--allowed-tools" | "--tools") {
            swallowed_by_tool_list(&values)
        } else if crate::PRESCAN_VARIADIC_OPTIONS.contains(&option) {
            values.get(1..).and_then(|rest| rest.last()).filter(|value| reads_as_prose(value)).cloned()
        } else {
            None
        };
        if let Some(text) = swallowed {
            if matches!(option, "--allowedTools" | "--allowed-tools" | "--tools") {
                return Some(format!(
                    "\"{}\" was read as a value of {option}, not as a prompt \u{b7} put a prompt before {option} or after --\nClaude Code stopped before granting tools \u{b7} for a tool list, use one value, such as {option} \"Read,Grep\"",
                    display_value(&text, 40)
                ));
            }
        }
        n = end + 1;
    }
    None
}

fn first_positional(args: &[String]) -> Option<usize> {
    let mut n = 0;
    while n < args.len() {
        if args[n] == "--" {
            return (n + 1 < args.len()).then_some(n + 1);
        }
        if !is_option(&args[n]) {
            return Some(n);
        }
        n = option_end(args, n) + 1;
    }
    None
}

pub(crate) fn has_prompt(args: &[String]) -> bool {
    let args = normalized(args);
    first_positional(&args).is_some_and(|at| at == 0 || args[at].chars().any(char::is_whitespace))
}

fn errno_name(code: i32) -> Option<&'static str> {
    Some(match code {
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::ENOENT => "ENOENT",
        libc::ENOTDIR => "ENOTDIR",
        libc::EIO => "EIO",
        #[cfg(unix)]
        libc::ESTALE => "ESTALE",
        libc::ENAMETOOLONG => "ENAMETOOLONG",
        libc::ELOOP => "ELOOP",
        libc::EMFILE => "EMFILE",
        libc::ENFILE => "ENFILE",
        libc::ENOMEM => "ENOMEM",
        libc::ETIMEDOUT => "ETIMEDOUT",
        libc::EINVAL => "EINVAL",
        _ => return None,
    })
}

fn unreadable_cwd(code: Option<&str>) -> String {
    let code = code.map(|code| format!(" ({code})")).unwrap_or_default();
    format!("Can't read the current directory{code}. Start Claude Code from a different directory.")
}

pub(crate) fn cwd_problem() -> Option<String> {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            if error.kind() == std::io::ErrorKind::NotFound {
                return Some("The current directory no longer exists (it was deleted or moved). Start Claude Code from an existing directory.".into());
            }
            return Some(unreadable_cwd(crate::platform::errno(&error).and_then(errno_name)));
        }
    };
    let host_checked = crate::runtime_env::var("CLAUDE_CODE_HOST_CHECKED_FOLDER").ok();
    crate::runtime_env::remove_var("CLAUDE_CODE_HOST_CHECKED_FOLDER");
    let under_cloud = !crate::env_registry::js_truthy("CLAUDECODE")
        && !crate::env_registry::js_truthy("CLAUDE_CODE_CHILD_SESSION")
        && crate::argv::args().any(|arg| arg == "--cloud" || arg.starts_with("--cloud="));
    if let (Some(checked), true) = (host_checked, under_cloud) {
        if !same_checked_folder(&checked, &cwd) {
            return Some(format!(
                "{}\nThis isn't the folder that the app checked, so Claude Code stopped.",
                unreadable_cwd(Some("ESTALE"))
            ));
        }
    }
    if cwd.to_string_lossy().contains('\u{fffd}') && !replacement_path_resolves(&cwd) {
        return Some(format!(
            "{}\nA folder name in this path has a character Claude Code can't read, so it can't be sure the path leads to this folder. You can rename that folder, or remove anything beside it with a nearly identical name.",
            unreadable_cwd(Some("EILSEQ"))
        ));
    }
    None
}

fn same_checked_folder(checked: &str, cwd: &Path) -> bool {
    use crate::platform::MetadataExt;
    let mut parts = checked.splitn(3, ':');
    let (Some(dev), Some(ino), Some(name)) = (parts.next(), parts.next(), parts.next()) else { return false };
    let (Ok(dev), Ok(ino)) = (dev.parse::<i128>(), ino.parse::<i128>()) else { return false };
    let Ok(meta) = crate::platform::stat(".") else { return false };
    let identity = |dev: i128, ino: i128, name: &str| format!("{}:{}:{}", dev as u32, ino as u64, name.to_lowercase());
    identity(dev, ino, name) == identity(i128::from(meta.dev()), i128::from(meta.ino()), &cwd.to_string_lossy())
}

fn replacement_path_resolves(cwd: &Path) -> bool {
    use crate::platform::MetadataExt;
    let mut walk = Some(cwd.to_path_buf());
    let mut up = std::path::PathBuf::from(".");
    while let Some(path) = walk {
        if !path.to_string_lossy().contains('\u{fffd}') {
            break;
        }
        if std::fs::symlink_metadata(&path).is_ok() {
            let by_name = crate::platform::stat(&path).ok().map(|m| (m.dev(), m.ino()));
            let by_dots = crate::platform::stat(&up).ok().map(|m| (m.dev(), m.ino()));
            if by_name.is_none() || by_dots.is_none() || by_name != by_dots {
                return false;
            }
        }
        walk = path.parent().map(Path::to_path_buf);
        up.push("..");
    }
    true
}

fn initialize_option(args: &[String]) -> Option<&'static str> {
    if args.iter().take_while(|arg| *arg != "--").any(|arg| arg == "--managed-settings-in-initialize") {
        return Some("--managed-settings-in-initialize");
    }
    if args.iter().take_while(|arg| *arg != "--").any(|arg| arg == "--initialize-fields" || arg.starts_with("--initialize-fields=")) {
        return Some("--initialize-fields");
    }
    args.iter().take_while(|arg| *arg != "--").any(|arg| arg == "--await-initialize").then_some("--await-initialize")
}

pub(crate) fn refuse_initialize_beside_background(args: &[String]) {
    let Some(option) = initialize_option(args) else { return };
    console_exit(&format!(
        "Error: {option} can't be combined with `--bg`, `--background`, `--routine`, `--worktree --tmux` or a background session command such as `claude logs`: none of those reads the initialize request, so managed settings, settings, denied tools, added directories, plugins or MCP servers sent in it would be lost. Nothing was started. Remove those options, or remove {option} and pass the values with --managed-settings, --settings, --disallowedTools, --add-dir, --plugin-dir or --mcp-config."
    ));
}

fn console_exit(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(1)
}

const INITIALIZE_FIELDS: [&str; 3] = ["settings", "disallowedTools", "additionalDirectories"];

pub(crate) fn initialize_fields_error(value: &str) -> Option<String> {
    value.split(',').find(|name| !INITIALIZE_FIELDS.contains(name)).map(|name| {
        format!("This Claude Code does not take \"{name}\" in --initialize-fields. Update Claude Code, or send the value by its flag.")
    })
}

pub(crate) fn instruction_dirs_error(value: &str) -> Option<String> {
    let ok = serde_json::from_str::<serde_json::Value>(value).ok().and_then(|parsed| {
        parsed.as_array().map(|list| list.iter().all(|item| item.as_str().is_some_and(|path| path.starts_with('/') && !path.contains('\0'))))
    });
    (ok != Some(true)).then(|| "Expected a JSON list of absolute paths.".to_string())
}

pub(crate) struct InitializeLaunch<'a> {
    pub root_command: bool,
    pub await_initialize: bool,
    pub managed_settings_in_initialize: bool,
    pub fields: &'a [String],
    pub input_stream_json: bool,
    pub sdk_url: bool,
    pub sdk_url_rejection: Option<String>,
    pub managed_settings: bool,
    pub settings: bool,
    pub disallowed_tools: bool,
    pub add_dir: bool,
}

pub(crate) fn initialize_refusal(launch: &InitializeLaunch) -> Option<String> {
    const WHERE: &str = "requires --await-initialize and --input-format=stream-json with stdin piped, and cannot be used with --sdk-url or a subcommand.";
    let readable = launch.root_command
        && launch.await_initialize
        && launch.input_stream_json
        && !launch.sdk_url
        && !std::io::stdin().is_terminal();
    if launch.managed_settings_in_initialize {
        if launch.managed_settings {
            return Some("Error: --managed-settings-in-initialize cannot be used with --managed-settings.".into());
        }
        if !readable {
            return Some(format!("Error: --managed-settings-in-initialize {WHERE}"));
        }
    }
    if !launch.fields.is_empty() {
        for (field, given, flag) in [
            ("settings", launch.settings, "--settings"),
            ("disallowedTools", launch.disallowed_tools, "--disallowedTools"),
            ("additionalDirectories", launch.add_dir, "--add-dir"),
        ] {
            if launch.fields.iter().any(|name| name == field) && given {
                return Some(format!("Error: --initialize-fields={field} cannot be used with {flag}."));
            }
        }
        if !readable {
            return Some(format!("Error: --initialize-fields {WHERE}"));
        }
    }
    if launch.root_command && launch.await_initialize {
        if !launch.input_stream_json {
            return Some("Error: --await-initialize requires --input-format=stream-json.".into());
        }
        if let Some(reason) = &launch.sdk_url_rejection {
            return Some(format!("Error: --sdk-url rejected: {reason}. This flag is reserved for Remote Control worker processes connecting to Anthropic's backend."));
        }
        if launch.sdk_url {
            return Some("Error: --await-initialize cannot be used with --sdk-url.".into());
        }
    }
    None
}

pub(crate) fn project_root_refusal(root: Option<&str>, tree_ready_file: Option<&str>, cwd: &Path) -> Option<String> {
    let absolute = |text: &str| text.starts_with('/');
    let mut resolved: Option<std::path::PathBuf> = None;
    if let Some(root) = root {
        if !absolute(root) {
            return Some("Error: --project-config-root must be an absolute local path".into());
        }
        match crate::platform::canonicalize(root).and_then(|real| std::fs::read_dir(&real).map(|_| real)) {
            Ok(real) => resolved = Some(real),
            Err(_) => return Some("Error: --project-config-root is not an existing directory that this user can list".into()),
        }
    }
    let file = tree_ready_file?;
    let inside = |outer: &Path, inner: &Path| inner.starts_with(outer);
    match &resolved {
        Some(root) if !inside(cwd, root) => {}
        _ => return Some("Error: --tree-ready-file requires a --project-config-root outside the working directory".into()),
    }
    let root = resolved.as_deref()?;
    if !absolute(file) || inside(cwd, Path::new(file)) || inside(root, Path::new(file)) {
        return Some("Error: --tree-ready-file must be an absolute local path outside the working directory and the --project-config-root".into());
    }
    None
}

pub(crate) fn refuse(message: &str) -> ! {
    fail(message, 1)
}

pub(crate) fn bypass_refused_as_root(uid: u32, is_sandbox: Option<&str>, bubblewrap: Option<&str>) -> bool {
    uid == 0 && is_sandbox != Some("1") && bubblewrap.is_none_or(str::is_empty)
}

const BYPASS_ROOT_MESSAGE: &str = "--dangerously-skip-permissions cannot be used with root/sudo privileges for security reasons";

pub(crate) fn refuse_bypass_as_root(bypass_asked: bool) {
    if !bypass_asked {
        return;
    }
    let Some(uid) = crate::platform::getuid() else { return };
    let sandbox = crate::runtime_env::var("IS_SANDBOX").ok();
    let bubblewrap = crate::runtime_env::var("CLAUDE_CODE_BUBBLEWRAP").ok();
    if bypass_refused_as_root(uid, sandbox.as_deref(), bubblewrap.as_deref()) {
        console_exit_with_result(BYPASS_ROOT_MESSAGE, "bypass_root");
    }
}

fn console_exit_with_result(message: &str, reason: &str) -> ! {
    crate::console::error(message);
    write_failure_result(message, reason);
    std::process::exit(1)
}

pub(crate) fn write_failure_result(message: &str, reason: &str) {
    crate::console::exit_cause(reason);
    let always = ["org_config_required_unavailable", "org_config_refused", "config_file_invalid", "org_signin_ended"];
    let asked = crate::env_registry::env_bool("CLAUDE_CODE_STARTUP_FAILURE_RESULTS");
    if !(asked || always.contains(&reason)) {
        return;
    }
    emit_failure_result(message, reason);
}

fn emit_failure_result(message: &str, reason: &str) {
    let tail: Vec<String> = crate::argv::args().skip(1).collect();
    let stream = option_value("--output-format", &tail).as_deref() == Some("stream-json")
        || option_value("--input-format", &tail).as_deref() == Some("stream-json");
    if !stream {
        return;
    }
    let session = option_value("--session-id", &tail).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut value = crate::output::startup_failure_result(&session, message, None);
    // The reason sits before `result_index`, which closes the base record.
    let result_index = value.as_object_mut().and_then(|map| map.remove("result_index"));
    value["startup_failure_reason"] = serde_json::json!(reason);
    if let Some(index) = result_index {
        value["result_index"] = index;
    }
    value["model_usage_since_last_result"] = serde_json::json!({});
    value["written_at"] = serde_json::json!(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
    let _ = crate::output::emit(&value);
}

const SANDBOX_GATE: &str = "tengu_mossy_karp";

fn flag_sandbox(text: &str) -> Option<serde_json::Value> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(map)) => map.get("sandbox").cloned(),
        _ => {
            let found = text.match_indices("sandbox").any(|(at, word)| {
                let before = text[..at].chars().next_back();
                let rest = &text[at + word.len()..];
                let after = rest.strip_prefix(['"', '\'']).unwrap_or(rest).trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
                !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') && after.starts_with(':')
            });
            found.then_some(serde_json::Value::Bool(true))
        }
    }
}

fn flag_sandbox_reading(text: &str) -> Option<(bool, bool)> {
    let sandbox = flag_sandbox(text).filter(|value| !value.is_null())?;
    let enabled_value = if sandbox.is_object() { sandbox.get("enabled").cloned() } else { Some(sandbox.clone()) };
    if enabled_value == Some(serde_json::Value::Bool(false)) {
        return None;
    }
    let turns_on = enabled_value.as_ref().is_some_and(|value| !value.is_null());
    let allows_unsandboxed = sandbox.get("failIfUnavailable") == Some(&serde_json::Value::Bool(false));
    Some((turns_on, allows_unsandboxed))
}

pub(crate) fn sandbox_flag_guard(flag: Option<&str>, stream_json: bool) {
    let Some(flag) = flag else { return };
    let inline = flag.trim_start().starts_with('{');
    let Some(text) = (if inline { Some(flag.to_string()) } else { std::fs::read_to_string(flag).ok() }) else { return };
    let Some((turns_on, allows_unsandboxed)) = flag_sandbox_reading(&text) else { return };
    let label = if inline { "--settings (inline JSON)" } else { flag };
    let first = crate::settings_errors::all().into_iter().find(|error| error.file == label && error.stops());
    let Some(first) = first else { return };
    let enabled_elsewhere = crate::sandbox::Policy::session().enabled;
    if !((turns_on || enabled_elsewhere) && config::growthbook_gate(SANDBOX_GATE)) {
        return;
    }
    if allows_unsandboxed && enabled_elsewhere {
        return;
    }
    let place = [first.path.as_str(), first.message.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(": ");
    let detail = if place.is_empty() { String::new() } else { format!(" ({place})") };
    let reason = format!(
        "the settings passed with --settings or the SDK's settings option configure the sandbox but failed validation, so none of them apply{detail}. Fix them and start again"
    );
    if !allows_unsandboxed {
        if stream_json {
            emit_failure_result(
                &format!("Sandbox required but unavailable: {reason}. Set sandbox.failIfUnavailable=false to allow unsandboxed execution."),
                "sandbox_required_unavailable",
            );
        }
        eprint!("\nError: sandbox required but unavailable: {reason}\n  Refusing to start without a working sandbox (see sandbox.failIfUnavailable).\n\n");
        std::process::exit(1);
    }
    eprint!("\n\u{26a0} Sandbox disabled: {reason}\n  Commands will run WITHOUT sandboxing. Network and filesystem restrictions will NOT be enforced.\n\n");
}

pub(crate) const NO_KEYBOARD: &str = "Claude Code can't read the keyboard here: stdin is not a terminal (it is piped, redirected, or supplied by the program that launched claude)";

pub(crate) fn stdin_not_terminal_refusal(tail: &[String]) -> Option<String> {
    let n = normalized(tail);
    let interactive = std::io::stdout().is_terminal()
        && !std::io::stdin().is_terminal()
        && !is_print_launch(&n)
        && option_value("--input-format", &n).as_deref() != Some("stream-json");
    if !interactive {
        return None;
    }
    let lines = if std::fs::OpenOptions::new().read(true).open("/dev/tty").is_err() {
        format!("{NO_KEYBOARD}, and the terminal device (/dev/tty) couldn't be opened to read the keyboard instead.\nStart claude directly from a terminal.")
    } else {
        return None;
    };
    Some(format!(
        "{lines}\nTo send text as a prompt and print the reply instead, add -p; it also works with --continue and --resume <session-id> (for example: cat notes.md | claude -p --continue)."
    ))
}

static CHECKPOINTS: std::sync::Mutex<Vec<(std::time::Instant, &'static str)>> = std::sync::Mutex::new(Vec::new());

fn profiling() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_PROFILE_STARTUP").is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

pub(crate) fn profile_checkpoint(name: &'static str) {
    if !profiling() {
        return;
    }
    if let Ok(mut points) = CHECKPOINTS.lock() {
        if points.is_empty() {
            points.push((std::time::Instant::now(), "profiler_initialized"));
        }
        points.push((std::time::Instant::now(), name));
    }
}

fn report_text(marks: &[(f64, &str)]) -> String {
    let rule = "=".repeat(80);
    let mut lines = vec![rule.clone(), "STARTUP PROFILING REPORT".to_string(), rule.clone(), String::new()];
    let mut previous = 0.0;
    for (since, name) in marks {
        lines.push(format!("[+{since:>8.3}ms] (+{:>7.3}ms) {name}", since - previous));
        previous = *since;
    }
    lines.push(String::new());
    lines.push(format!("Total startup time: {:.3}ms", marks.last().map_or(0.0, |(since, _)| *since)));
    lines.push(rule);
    lines.join("\n")
}

pub(crate) fn profile_report() {
    if !profiling() {
        return;
    }
    profile_checkpoint("headless_turn_start");
    let Ok(points) = CHECKPOINTS.lock() else { return };
    let Some(first) = points.first().map(|(at, _)| *at) else { return };
    let marks: Vec<(f64, &str)> = points.iter().map(|(at, name)| (at.duration_since(first).as_secs_f64() * 1000.0, *name)).collect();
    let text = report_text(&marks);
    let session = option_value("--session-id", &crate::argv::args().skip(1).collect::<Vec<_>>()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let folder = config::config_dir().join("startup-perf");
    let mut load = [0f64; 1];
    // SAFETY: `load` has room for the one sample asked for.
    #[cfg(unix)]
    let sampled = unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } == 1;
    // libuv's `uv_loadavg` reports zeros on Windows.
    #[cfg(windows)]
    let sampled = true;
    let mut metadata = serde_json::json!({"late": false, "checkpoint_count": marks.len()});
    if sampled {
        metadata["load_avg_1m"] = serde_json::json!((load[0] * 100.0).round() / 100.0);
    }
    let detail = serde_json::json!({
        "metadata": metadata,
        "marks": marks.iter().map(|(since, name)| serde_json::json!({"name": name, "startTime": since})).collect::<Vec<_>>(),
        "memory": [],
        "headlessTurn0Marks": [],
    });
    if std::fs::create_dir_all(&folder).is_ok() {
        let _ = std::fs::write(folder.join(format!("{session}.txt")), &text);
        if let Ok(json) = serde_json::to_string_pretty(&detail) {
            let _ = std::fs::write(folder.join(format!("{session}.json")), json);
        }
    }
    crate::skills::debug_log_line("Startup profiling report:");
    crate::skills::debug_log_line(&text);
}

pub(crate) fn version_window_refusal(
    current: &str,
    minimum: Option<&str>,
    maximum: Option<&str>,
    top_level_command: Option<&str>,
) -> Option<String> {
    use crate::updater::Version;
    use std::cmp::Ordering;
    let minimum = minimum.filter(|text| !text.is_empty());
    let maximum = maximum.filter(|text| !text.is_empty());
    if minimum.is_none() && maximum.is_none() {
        return None;
    }
    if matches!(top_level_command, Some("update" | "install" | "doctor")) {
        return None;
    }
    let running = Version::parse(current)?;
    if let Some(min) = minimum {
        match Version::parse(min) {
            None => crate::skills::debug_log_line(&format!("requiredMinimumVersion '{min}' is not a valid semver version \u{2014} ignoring")),
            Some(floor) if running.order(&floor) == Ordering::Less => {
                return Some(format!(
                    "Claude Code {current} is older than the minimum version required by your organization ({min}).\nUpdate Claude Code using your organization's approved method, then try again. If automatic updates are available, `claude update` may also work."
                ));
            }
            Some(_) => {}
        }
    }
    if let Some(max) = maximum {
        match Version::parse(max) {
            None => crate::skills::debug_log_line(&format!("requiredMaximumVersion '{max}' is not a valid semver version \u{2014} ignoring")),
            Some(ceiling) if running.order(&ceiling) == Ordering::Greater => {
                return Some(format!(
                    "Claude Code {current} is newer than the maximum version allowed by your organization ({max}).\nYour organization requires version {max} or older. Install an approved version using your organization's approved method. `claude install <version>` may also work."
                ));
            }
            Some(_) => {}
        }
    }
    None
}

pub(crate) fn version_policy_refusal(top_level_command: Option<&str>) -> Option<String> {
    let policy = crate::managed_settings::resolve()
        .map(serde_json::Value::Object)
        .filter(|value| serde_json::from_value::<config::Settings>(value.clone()).is_ok())?;
    let text = |key: &str| policy.get(key).and_then(serde_json::Value::as_str).map(str::to_string);
    version_window_refusal(
        config::VERSION,
        text("requiredMinimumVersion").as_deref(),
        text("requiredMaximumVersion").as_deref(),
        top_level_command,
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MinimumNotice {
    pub(crate) minimum_version: String,
    pub(crate) upcoming: bool,
    pub(crate) sentence: String,
}

pub(crate) fn minimum_version_notice(
    own: &str,
    announced: (&str, &str),
    now_ms: i64,
    required_maximum: Option<&str>,
    updates_disabled: bool,
    entrypoint: &str,
) -> Option<MinimumNotice> {
    use crate::updater::Version;
    use chrono::{Datelike, Duration, NaiveDate};
    use std::cmp::Ordering;
    if entrypoint != "cli" && entrypoint != "sdk-cli" {
        return None;
    }
    static CORE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([0-9]{1,6})\.([0-9]{1,6})\.([0-9]{1,6})(?:-|$)").expect("valid regex"));
    let parts = CORE.captures(own)?;
    let own_core = format!("{}.{}.{}", &parts[1].parse::<u64>().ok()?, &parts[2].parse::<u64>().ok()?, &parts[3].parse::<u64>().ok()?);
    let minimum = announced.0.split('.').map(|part| part.parse::<u64>().map(|number| number.to_string())).collect::<Result<Vec<_>, _>>().ok()?.join(".");
    let below = |version: &str, other: &str| match (Version::parse(version), Version::parse(other)) {
        (Some(version), Some(other)) => version.order(&other) == Ordering::Less,
        _ => false,
    };
    if !below(&own_core, &minimum) {
        return None;
    }
    let mut date = announced.1.split('-').map(|part| part.parse::<u32>());
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    // `Date.UTC` rolls a day past the month's end into the next one.
    let day_one = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, 1)?;
    let announced_day = day_one + Duration::days(i64::from(day) - 1);
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let shown = format!("{} {}, {}", MONTHS[announced_day.month0() as usize], announced_day.day(), announced_day.year());
    let cutover = announced_day.and_hms_opt(17, 0, 0)?.and_utc().timestamp_millis();
    let upcoming = now_ms < cutover;
    let ceiling = required_maximum.filter(|text| !text.is_empty()).and_then(Version::parse).map(|version| version.to_string());
    let advice = if ceiling.as_deref().is_some_and(|ceiling| below(ceiling, &minimum)) {
        "Ask your admin to raise requiredMaximumVersion.".to_string()
    } else if updates_disabled || ceiling.is_some() {
        format!("Ask your IT team for {minimum} or later.")
    } else {
        "Run 'claude update'.".to_string()
    };
    let sentence = format!("Claude Code {minimum} or later is required for your organization. You're on {own}. {advice}");
    Some(MinimumNotice { minimum_version: minimum, upcoming, sentence: if upcoming { format!("From {shown}, {sentence}") } else { sentence } })
}

pub(crate) fn announced_minimum_notice() -> Option<MinimumNotice> {
    let announced = crate::policy_limits::upcoming_minimum_version()?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let loaded = config::load_settings(&cwd, None, None, false);
    let maximum = loaded
        .per_source
        .iter()
        .find(|(name, _)| name == "policySettings")
        .and_then(|(_, value)| value.get("requiredMaximumVersion")?.as_str().map(str::to_string));
    let updates_disabled = crate::env_registry::env_bool("DISABLE_UPDATES");
    minimum_version_notice(
        config::VERSION,
        (&announced.0, &announced.1),
        chrono::Utc::now().timestamp_millis(),
        maximum.as_deref(),
        updates_disabled,
        crate::transcript::entrypoint(),
    )
}

static MINIMUM_CHECKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

pub(crate) fn minimum_notice_for_revision(revision: u64) -> Option<MinimumNotice> {
    if MINIMUM_CHECKED.swap(revision, std::sync::atomic::Ordering::Relaxed) == revision {
        return None;
    }
    announced_minimum_notice()
}

pub(crate) const GIT_NOT_INSTALLED: &str = "git is not installed on this Mac. To install it, run xcode-select --install, then try again.";

pub(crate) fn git_stand_in(name: &str, developer_dir: Option<&str>, path: Option<&str>) -> bool {
    git_stand_in_at(name, developer_dir, path, "/usr/bin/git", Path::new("/Library/Developer/CommandLineTools"), Path::new("/var/db/xcode_select_link"), Path::new("/Applications"))
}

fn git_stand_in_at(name: &str, developer_dir: Option<&str>, path: Option<&str>, shim: &str, tools: &Path, link: &Path, applications: &Path) -> bool {
    if developer_dir.is_some_and(|dir| !dir.is_empty()) {
        return false;
    }
    let found = if name.contains('/') {
        Some(name.to_string())
    } else {
        path.unwrap_or("")
            .split(':')
            .filter(|dir| Path::new(dir).is_absolute())
            .map(|dir| Path::new(dir).join(name))
            .find(|candidate| candidate.exists())
            .map(|candidate| candidate.display().to_string())
    };
    if found.as_deref() != Some(shim) || tools.metadata().is_ok() || link.symlink_metadata().is_ok() {
        return false;
    }
    static XCODE_APP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^Xcode.*\.app$").expect("valid regex"));
    match std::fs::read_dir(applications) {
        Ok(entries) => !entries.filter_map(Result::ok).any(|entry| XCODE_APP.is_match(&entry.file_name().to_string_lossy())),
        Err(_) => false,
    }
}

pub(crate) fn git_is_stand_in() -> bool {
    git_stand_in("git", crate::runtime_env::var("DEVELOPER_DIR").ok().as_deref(), crate::runtime_env::var("PATH").ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn combined_shorts_keep_the_value_of_the_first_value_flag() {
        assert_eq!(split_shorts("-dmcp"), ["-d=mcp"]);
        assert_eq!(split_shorts("-pc"), ["-p", "-c"]);
        assert_eq!(split_shorts("--debug"), ["--debug"]);
    }

    #[test]
    fn tool_list_swallowing_a_prompt_is_found() {
        let found = tool_list_swallowed_prompt(&args(&["--allowed-tools", "Read", "summarize this file please", "--model", "haiku"]));
        assert_eq!(
            found.as_deref(),
            Some("\"summarize this file please\" was read as a value of --allowed-tools, not as a prompt \u{b7} put a prompt before --allowed-tools or after --\nClaude Code stopped before granting tools \u{b7} for a tool list, use one value, such as --allowed-tools \"Read,Grep\"")
        );
        assert_eq!(tool_list_swallowed_prompt(&args(&["--allowedTools", "Read,Bash(git status)", "--", "hi"])), None);
        assert_eq!(tool_list_swallowed_prompt(&args(&["hi", "--allowedTools", "Read", "Bash"])), None);
    }

    #[test]
    fn root_is_refused_only_outside_a_deliberate_sandbox() {
        assert!(bypass_refused_as_root(0, None, None));
        assert!(!bypass_refused_as_root(0, Some("1"), None));
        assert!(!bypass_refused_as_root(0, None, Some("1")));
        assert!(!bypass_refused_as_root(501, None, None));
        assert!(bypass_refused_as_root(0, Some("0"), Some("")));
    }

    #[test]
    fn version_window_refuses_below_minimum_and_above_maximum() {
        let below = version_window_refusal("2.1.337", Some("2.2.0"), None, None).unwrap();
        assert!(below.starts_with("Claude Code 2.1.337 is older than the minimum version required by your organization (2.2.0)."));
        let above = version_window_refusal("2.1.337", None, Some("2.0.0"), Some("mcp")).unwrap();
        assert!(above.starts_with("Claude Code 2.1.337 is newer than the maximum version allowed by your organization (2.0.0)."));
        assert_eq!(version_window_refusal("2.1.337", Some("2.2.0"), Some("2.0.0"), Some("update")), None);
        assert_eq!(version_window_refusal("2.1.337", Some("2.1.337"), Some("2.1.337"), None), None);
        assert_eq!(version_window_refusal("2.1.337", Some("garbage"), Some("also-garbage"), None), None);
    }

    #[test]
    fn cwd_messages_name_the_errno() {
        assert_eq!(
            unreadable_cwd(Some("EACCES")),
            "Can't read the current directory (EACCES). Start Claude Code from a different directory."
        );
        assert_eq!(unreadable_cwd(None), "Can't read the current directory. Start Claude Code from a different directory.");
    }
}

#[cfg(test)]
mod minimum_notice_tests {
    use super::*;

    const BEFORE_CUTOVER: i64 = 1_804_248_000_000;
    const AFTER_CUTOVER: i64 = 1_804_269_600_000;

    fn notice(own: &str, announced: (&str, &str), now: i64, maximum: Option<&str>, disabled: bool, entrypoint: &str) -> Option<MinimumNotice> {
        minimum_version_notice(own, announced, now, maximum, disabled, entrypoint)
    }

    #[test]
    fn an_upcoming_minimum_names_its_date_and_the_update_command() {
        let found = notice("2.1.337", ("2.2.0", "2027-03-05"), BEFORE_CUTOVER, None, false, "cli").unwrap();
        assert!(found.upcoming);
        assert_eq!(found.minimum_version, "2.2.0");
        assert_eq!(
            found.sentence,
            "From Mar 5, 2027, Claude Code 2.2.0 or later is required for your organization. You're on 2.1.337. Run 'claude update'."
        );
    }

    #[test]
    fn after_the_cutover_the_sentence_drops_the_date() {
        let found = notice("2.1.337", ("2.2.0", "2027-03-05"), AFTER_CUTOVER, None, false, "sdk-cli").unwrap();
        assert!(!found.upcoming);
        assert_eq!(found.sentence, "Claude Code 2.2.0 or later is required for your organization. You're on 2.1.337. Run 'claude update'.");
    }

    #[test]
    fn the_advice_follows_who_controls_updates() {
        let advice = |maximum: Option<&str>, disabled: bool| {
            notice("2.1.337", ("2.2.0", "2027-03-05"), AFTER_CUTOVER, maximum, disabled, "cli").unwrap().sentence.rsplit(". ").next().unwrap().to_string()
        };
        assert_eq!(advice(None, true), "Ask your IT team for 2.2.0 or later.");
        assert_eq!(advice(Some("2.5.0"), false), "Ask your IT team for 2.2.0 or later.");
        assert_eq!(advice(Some("2.1.400"), false), "Ask your admin to raise requiredMaximumVersion.");
        assert_eq!(advice(Some("not a version"), false), "Run 'claude update'.");
    }

    #[test]
    fn no_notice_for_a_current_version_another_entrypoint_or_a_prerelease_of_it() {
        assert_eq!(notice("2.2.0", ("2.2.0", "2027-03-05"), BEFORE_CUTOVER, None, false, "cli"), None);
        assert_eq!(notice("2.3.1", ("2.2.0", "2027-03-05"), BEFORE_CUTOVER, None, false, "cli"), None);
        assert_eq!(notice("2.1.337", ("2.2.0", "2027-03-05"), BEFORE_CUTOVER, None, false, "claude-vscode"), None);
        assert_eq!(notice("garbage", ("2.2.0", "2027-03-05"), BEFORE_CUTOVER, None, false, "cli"), None);
        assert_eq!(notice("2.2.0-rc.1", ("2.2.0", "2027-03-05"), BEFORE_CUTOVER, None, false, "cli"), None);
    }

    #[test]
    fn leading_zeros_fold_and_a_day_past_the_month_rolls_over() {
        let found = notice("2.1.337", ("02.02.00", "2027-02-31"), BEFORE_CUTOVER - 864_000_000, None, false, "cli").unwrap();
        assert_eq!(found.minimum_version, "2.2.0");
        assert!(found.sentence.starts_with("From Mar 3, 2027, "), "{}", found.sentence);
    }
}

#[cfg(all(test, unix))]
mod git_stand_in_tests {
    use super::*;

    struct Machine {
        root: std::path::PathBuf,
    }

    impl Machine {
        fn new() -> Machine {
            let root = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("git-stand-in-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join("bin")).unwrap();
            std::fs::create_dir_all(root.join("Applications")).unwrap();
            std::fs::write(root.join("bin/git"), b"").unwrap();
            Machine { root }
        }

        fn shim(&self) -> String {
            self.root.join("bin/git").display().to_string()
        }

        fn path(&self) -> String {
            format!("relative/bin:{}", self.root.join("bin").display())
        }

        fn check(&self, name: &str, developer_dir: Option<&str>) -> bool {
            git_stand_in_at(
                name,
                developer_dir,
                Some(&self.path()),
                &self.shim(),
                &self.root.join("CommandLineTools"),
                &self.root.join("xcode_select_link"),
                &self.root.join("Applications"),
            )
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn the_stand_in_is_git_on_a_machine_with_no_developer_tools() {
        let machine = Machine::new();
        assert!(machine.check("git", None));
        assert!(machine.check(&machine.shim(), None), "a path with a slash is taken as it is");
        assert!(!machine.check("hg", None), "a program that is not found is not the stand-in");
        assert!(!machine.check("/usr/local/bin/git", None), "only the stand-in's own path counts");
    }

    #[test]
    fn any_developer_tools_make_the_stand_in_real() {
        let machine = Machine::new();
        assert!(!machine.check("git", Some("/Applications/Xcode.app/Contents/Developer")));
        assert!(machine.check("git", Some("")), "an empty DEVELOPER_DIR is unset");
        std::fs::create_dir(machine.root.join("CommandLineTools")).unwrap();
        assert!(!machine.check("git", None));
        std::fs::remove_dir(machine.root.join("CommandLineTools")).unwrap();
        crate::platform::symlink("/nowhere", machine.root.join("xcode_select_link")).unwrap();
        assert!(!machine.check("git", None), "a dangling xcode_select_link still counts");
        std::fs::remove_file(machine.root.join("xcode_select_link")).unwrap();
        std::fs::create_dir(machine.root.join("Applications/xcode-beta.app")).unwrap();
        assert!(!machine.check("git", None), "Xcode in any case and edition counts");
    }

    #[test]
    fn a_machine_without_applications_is_not_a_mac() {
        let machine = Machine::new();
        std::fs::remove_dir(machine.root.join("Applications")).unwrap();
        assert!(!machine.check("git", None));
    }

    #[test]
    fn the_refusal_is_the_reference_sentence() {
        assert_eq!(GIT_NOT_INSTALLED, "git is not installed on this Mac. To install it, run xcode-select --install, then try again.");
    }
}

#[cfg(test)]
mod profile_report_tests {
    use super::*;

    #[test]
    fn the_report_pads_each_time_to_the_width_the_reference_uses() {
        let text = report_text(&[(12.3456, "cli_entry"), (30.0, "run_after_parse")]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 9);
        assert_eq!(lines[0], "=".repeat(80));
        assert_eq!(lines[1], "STARTUP PROFILING REPORT");
        assert_eq!(lines[4], "[+  12.346ms] (+ 12.346ms) cli_entry");
        assert_eq!(lines[5], "[+  30.000ms] (+ 17.654ms) run_after_parse");
        assert_eq!(lines[7], "Total startup time: 30.000ms");
        assert_eq!(lines[8], "=".repeat(80));
    }
}

#[cfg(test)]
mod flag_sandbox_tests {
    use super::*;

    #[test]
    fn invalid_settings_text_with_a_sandbox_key_turns_the_sandbox_on() {
        assert_eq!(flag_sandbox_reading(r#"{"sandbox": {"enabled": false}"#), Some((true, false)));
        assert_eq!(flag_sandbox_reading("{sandbox: {enabled: false}"), Some((true, false)));
        assert_eq!(flag_sandbox_reading("{'sandbox' :false"), Some((true, false)));
        assert_eq!(flag_sandbox_reading(r#"{"sandbox"": 1"#), None, "at most one quote after the key");
        assert_eq!(flag_sandbox_reading(r#"{"my-sandbox": 1,"#), None);
        assert_eq!(flag_sandbox_reading(r#"{"nosandbox": 1,"#), None);
        assert_eq!(flag_sandbox_reading(r#"{"sandbox": {"enabled": false}}"#), None);
        assert_eq!(flag_sandbox_reading(r#"{"sandbox": null}"#), None);
        assert_eq!(flag_sandbox_reading(r#"{"sandbox": {"failIfUnavailable": false}}"#), Some((false, true)));
        assert_eq!(flag_sandbox_reading(r#"{"sandbox": {"enabled": true, "failIfUnavailable": "no"}}"#), Some((true, false)));
        assert_eq!(flag_sandbox_reading(r#"{"permissions": {}}"#), None);
    }
}
