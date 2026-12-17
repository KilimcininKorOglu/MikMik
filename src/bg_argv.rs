use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

const BACKGROUND: [&str; 2] = ["--bg", "--background"];

const PEELED: [&str; 4] = ["-c", "-p", "-h", "-v"];

pub(crate) const KEPT_VALUE: &[&str] = &[
    "--model", "-m", "--permission-mode", "--inherit-permission-mode", "--launch-model-request", "--proactivity", "--agent", "--agents",
    "--routine", "--effort", "--fast-mode", "--add-dir", "--mcp-config", "--settings", "--setting-sources", "--managed-settings",
    "--client-data-url", "--system-prompt", "--system-prompt-file", "--append-system-prompt", "--append-system-prompt-file",
    "--system-prompt-snapshot", "--append-subagent-system-prompt", "--append-subagent-system-prompt-file", "--fallback-model", "--advisor",
    "--channels", "--watch-artifact", "--watch-artifact-no-autoreact", "--permission-prompt-tool", "--permission-prompts", "--allowed-tools",
    "--allowedTools", "--disallowed-tools", "--disallowedTools", "--tools", "--session-id", "--debug-file", "-n", "--name", "--autocompact",
    "--betas", "--file", "--max-budget-usd", "--max-thinking-tokens", "--max-turns", "--task-budget", "--plan-mode-instructions",
    "--plugin-dir", "--plugin-dir-no-mcp", "--plugin-url", "--rewind-files", "--thinking", "--thinking-display",
    "--remote-control-session-name-prefix", "--json-schema",
];

const OTHER_VALUE: &[&str] = &[
    "--resume-session-at", "--resume-drops-turn", "--project-config-root", "--tree-ready-file", "--instruction-dirs", "--exec",
    "--correlation-id", "--metadata",
];

const MULTI_VALUE: &[&str] = &[
    "--allowed-tools", "--allowedTools", "--disallowed-tools", "--disallowedTools", "--tools", "--mcp-config", "--betas", "--add-dir",
    "--file", "--channels",
];

const PLUGIN_SOURCES: [&str; 3] = ["--plugin-dir", "--plugin-dir-no-mcp", "--plugin-url"];

pub(crate) const KEPT_BARE: &[&str] = &[
    "--dangerously-skip-permissions", "--allow-dangerously-skip-permissions", "--strict-mcp-config",
    "--dangerously-allow-browser-network-access", "--restricted", "--disable-slash-commands", "--include-unsupported-models", "--verbose",
    "--reply-on-resume", "--ide", "--chrome", "--no-chrome", "--bare", "--safe-mode", "--brief", "--remote-control", "--rc", "--local",
    "--unsandboxed", "--personal", "--allow-other-models",
];

const OPTIONAL_VALUE: &[&str] = &[
    "-d", "--debug", "-r", "--resume", "--from-pr", "-w", "--worktree", "--teleport", "--cloud", "--remote", "--project", "--remote-control",
    "--rc", "--prompt-suggestions",
];

const TAKES_VALUE: &[&str] = &[
    "--prefill", "--prefill-b64", "--deep-link-repo", "--deep-link-last-fetch", "--deep-link-cwd-b64", "--handle-uri", "--settings",
    "--managed-settings", "--initialize-fields", "--setting-sources", "--client-data-url", "--watch-artifact", "--watch-artifact-no-autoreact",
    "--team-name", "--agent-id", "--agent-name", "--agent-color", "--parent-session-id", "--lead-verify-key", "--agent-type", "--model",
    "--launch-model-request", "--agent", "--routine", "--effort", "--fast-mode", "--permission-mode", "--inherit-permission-mode",
    "--proactivity", "--debug-file", "--system-prompt", "--system-prompt-file", "--append-system-prompt", "--append-system-prompt-file",
    "--system-prompt-snapshot", "--append-subagent-system-prompt", "--append-subagent-system-prompt-file", "--plan-mode-instructions",
    "--permission-prompt-tool", "--permission-prompts", "--json-schema", "--fallback-model", "--advisor", "--agents", "--name", "-n",
    "--allowedTools", "--allowed-tools", "--disallowedTools", "--disallowed-tools", "--tools", "--add-dir", "--mcp-config", "--betas", "--file",
    "--channels", "--dangerously-load-development-channels", "--plugin-dir", "--plugin-dir-no-mcp", "--plugin-url",
    "--remote-control-session-name-prefix", "--exec", "-m", "--sdk-url", "--thinking", "--thinking-display", "--max-thinking-tokens",
    "--max-turns", "--max-budget-usd", "--task-budget", "--autocompact", "--rewind-files", "--resume-session-at", "--resume-drops-turn",
    "--workload", "--output-format", "--input-format", "--teammate-mode", "--messaging-socket-path", "--session-id", "--environment", "--pool",
    "--ref", "--on-branch", "--correlation-id", "--metadata", "--forward-home-settings", "--project-config-root", "--tree-ready-file",
    "--instruction-dirs", "--attach-serve", "--runner-declares", "--session-began-as-copy",
];

const VARIADIC: &[&str] = &[
    "--allowedTools", "--allowed-tools", "--disallowedTools", "--disallowed-tools", "--tools", "--add-dir", "--mcp-config", "--betas", "--file",
    "--channels", "--dangerously-load-development-channels",
];

const HOME_PATH_FLAGS: [&str; 7] = [
    "--settings", "--mcp-config", "--agents", "--system-prompt-file", "--append-system-prompt-file",
    "--append-subagent-system-prompt-file", "--debug-file",
];

pub(crate) fn expand_home_flags(args: &mut [String], home: impl FnOnce() -> String) {
    let home = std::cell::LazyCell::new(home);
    for arg in args.iter_mut().take_while(|arg| arg.as_str() != "--") {
        let Some((flag, path)) = arg.split_once("=~") else { continue };
        if !path.is_empty() && !path.starts_with('/') {
            continue;
        }
        if (HOME_PATH_FLAGS.contains(&flag) || flag == "--add-dir") && !home.is_empty() {
            let at = flag.len() + 1;
            arg.replace_range(at..=at, if path.is_empty() { home.as_str() } else { home.trim_end_matches('/') });
        }
    }
}

const STDIN_LIMIT: usize = 1_048_576;

const ADD_DIR_GATE: &str = "bot_protected_tengu_rosy_fog";

fn value_flag(name: &str) -> bool {
    KEPT_VALUE.contains(&name) || OTHER_VALUE.contains(&name)
}

fn dot(c: char) -> bool {
    !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn is_flag(word: &str) -> bool {
    word.len() > 1 && word.starts_with('-')
}

fn glued(word: &str, letter: char) -> bool {
    let mut chars = word.chars();
    chars.next() == Some('-') && chars.next() == Some(letter) && chars.next().is_some_and(dot)
}

fn peel(word: &str) -> (Vec<String>, String) {
    let mut peeled = Vec::new();
    let mut rest = word.to_string();
    loop {
        let mut chars = rest.chars();
        let letter = match (chars.next(), chars.next(), chars.next()) {
            (Some('-'), Some(letter), Some(third)) if letter.is_ascii_alphabetic() && dot(third) => letter,
            _ => break,
        };
        let head = format!("-{letter}");
        if !PEELED.contains(&head.as_str()) {
            break;
        }
        rest = format!("-{}", &rest[2..]);
        peeled.push(head);
    }
    (peeled, rest)
}

fn values(args: &[String]) -> HashSet<usize> {
    let mut taken = HashSet::new();
    for (index, word) in args.iter().enumerate() {
        if taken.contains(&index) {
            continue;
        }
        if word == "--" {
            break;
        }
        let (_, rest) = peel(word);
        if word == "--resume" || rest == "-r" {
            continue;
        }
        if (word == "--remote-control" || word == "--rc") && args.get(index + 1).is_some_and(|next| !is_flag(next)) {
            taken.insert(index + 1);
            continue;
        }
        if !rest.contains('=') && value_flag(&rest) && index + 1 < args.len() {
            taken.insert(index + 1);
            if MULTI_VALUE.contains(&rest.as_str()) {
                let mut next = index + 2;
                while args.get(next).is_some_and(|word| !is_flag(word)) {
                    taken.insert(next);
                    next += 1;
                }
            }
        }
    }
    taken
}

fn separator(args: &[String]) -> Option<usize> {
    let taken = values(args);
    (0..args.len()).find(|index| args[*index] == "--" && !taken.contains(index))
}

fn before_separator(args: &[String]) -> &[String] {
    &args[..separator(args).unwrap_or(args.len())]
}

pub(crate) fn without_background(args: &[String]) -> Vec<String> {
    let split = separator(args);
    let head = &args[..split.unwrap_or(args.len())];
    let taken = values(head);
    let mut kept: Vec<String> =
        head.iter().enumerate().filter(|(index, word)| taken.contains(index) || !BACKGROUND.contains(&word.as_str())).map(|(_, word)| word.clone()).collect();
    if let Some(split) = split {
        kept.extend(args[split..].iter().cloned());
    }
    kept
}

fn pull_request(word: &str) -> bool {
    static PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        [
            r"(?i)^https?://[^/]+/[^/]+/[^/]+/pull/(\d+)/?(?:[?#].*)?$",
            r"(?i)^https?://[^/]+/[^?#]+/-/merge_requests/(\d+)/?(?:[?#].*)?$",
            r"^#(\d+)$",
        ]
        .map(|pattern| Regex::new(pattern).expect("valid pattern"))
    });
    PATTERNS.iter().any(|pattern| pattern.is_match(word))
}

pub(crate) fn move_worktree_flag(args: &[String]) -> Vec<String> {
    let head = before_separator(args);
    let taken = values(head);
    let mut kept = head.to_vec();
    let mut moved = Vec::new();
    for index in (0..kept.len()).rev() {
        let (_, rest) = peel(&kept[index]);
        if taken.contains(&index) || (rest != "-w" && rest != "--worktree") {
            continue;
        }
        let first = without_resume(&without_background(&kept[index + 1..])).into_iter().next();
        if first.is_some_and(|word| pull_request(&word)) && kept.get(index + 1).is_some_and(|next| is_flag(next)) {
            moved.insert(0, kept.remove(index));
        }
    }
    kept.extend(moved);
    kept.extend(args[head.len()..].iter().cloned());
    kept
}

fn option_end(args: &[String], index: usize) -> usize {
    let word = args[index].as_str();
    if OPTIONAL_VALUE.contains(&word) {
        return if args.get(index + 1).is_some_and(|next| !is_flag(next)) { index + 1 } else { index };
    }
    if !TAKES_VALUE.contains(&word) {
        return index;
    }
    let mut end = index + 1;
    if VARIADIC.contains(&word) {
        while end + 1 < args.len() && !is_flag(&args[end + 1]) {
            end += 1;
        }
    }
    end
}

pub(crate) fn split_value_lists(args: &[String]) -> Vec<String> {
    static DISALLOWED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^--disallowed-?[Tt]ools$").expect("valid pattern"));
    let head = before_separator(args);
    let taken = values(head);
    let mut out = Vec::new();
    let mut index = 0;
    while index < head.len() {
        let word = &head[index];
        let end = if taken.contains(&index) { index + 1 } else { (option_end(head, index) + 1).min(head.len()) };
        let given = &head[index + 1..end];
        let next = (!taken.contains(&index) && VARIADIC.contains(&word.as_str()) && !DISALLOWED.is_match(word))
            .then(|| without_resume(&without_background(&args[end..])).into_iter().next())
            .flatten();
        match next {
            Some(next) if !is_flag(&next) => out.extend(given.iter().map(|value| format!("{word}={value}"))),
            _ => {
                out.push(word.clone());
                out.extend(given.iter().cloned());
            }
        }
        index = end;
    }
    out.extend(args[head.len()..].iter().cloned());
    out
}

pub(crate) fn without_resume(args: &[String]) -> Vec<String> {
    let taken = values(args);
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if taken.contains(&index) {
            out.push(word.clone());
            index += 1;
            continue;
        }
        if word == "--" {
            out.extend(args[index..].iter().cloned());
            break;
        }
        if word == "--fork-session" || word == "--continue" || word.starts_with("--resume=") || word.starts_with("--session-id=") {
            index += 1;
            continue;
        }
        let (peeled, rest) = peel(word);
        if !peeled.is_empty() || rest == "-c" || rest.starts_with("-r") {
            let letters: String = peeled.iter().filter(|flag| flag.as_str() != "-c").map(|flag| &flag[1..]).collect();
            let bare_resume = rest == "-r";
            let tail = if rest == "-c" || glued(&rest, 'r') || bare_resume { "" } else { &rest[1..] };
            if !letters.is_empty() || !tail.is_empty() {
                out.push(format!("-{letters}{tail}"));
            }
            if bare_resume && args.get(index + 1).is_some_and(|next| !is_flag(next)) {
                index += 1;
            }
            index += 1;
            continue;
        }
        if word == "--session-id" {
            index += if index + 1 < args.len() { 2 } else { 1 };
            continue;
        }
        if word == "--resume" {
            index += if args.get(index + 1).is_some_and(|next| !is_flag(next)) { 2 } else { 1 };
            continue;
        }
        out.push(word.clone());
        index += 1;
    }
    out
}

fn without_session_id(args: &[String]) -> Vec<String> {
    let taken = values(args);
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if taken.contains(&index) {
            out.push(word.clone());
            index += 1;
            continue;
        }
        if word == "--" {
            out.extend(args[index..].iter().cloned());
            break;
        }
        if word.starts_with("--session-id=") {
            index += 1;
            continue;
        }
        if word == "--session-id" {
            index += if index + 1 < args.len() { 2 } else { 1 };
            continue;
        }
        out.push(word.clone());
        index += 1;
    }
    out
}

fn flags_only(args: &[String]) -> Vec<String> {
    let taken = values(args);
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if taken.contains(&index) {
            out.push(word.clone());
            index += 1;
            continue;
        }
        if !is_flag(word) {
            index += 1;
            continue;
        }
        let (_, rest) = peel(word);
        if word.contains('=') || KEPT_VALUE.contains(&rest.as_str()) || KEPT_BARE.contains(&word.as_str()) {
            out.push(word.clone());
            index += 1;
            continue;
        }
        if args.get(index + 1).is_some_and(|next| !is_flag(next)) && !taken.contains(&(index + 1)) {
            index += 2;
            continue;
        }
        out.push(word.clone());
        index += 1;
    }
    out
}

fn resume_target(args: &[String]) -> Option<String> {
    let taken = values(args);
    let mut target = None;
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if taken.contains(&index) {
            index += 1;
            continue;
        }
        if word == "--" {
            break;
        }
        if let Some(value) = word.strip_prefix("--resume=") {
            target = Some(value.to_string()).filter(|value| !value.is_empty());
            index += 1;
            continue;
        }
        let (_, rest) = peel(word);
        if glued(&rest, 'r') {
            target = Some(rest[2..].to_string());
            index += 1;
            continue;
        }
        if word == "--resume" || rest == "-r" {
            match args.get(index + 1) {
                Some(next) if !is_flag(next) => {
                    target = Some(next.clone());
                    index += 1;
                }
                _ => target = None,
            }
        }
        index += 1;
    }
    target
}

fn last_positional(args: &[String], resumed: Option<&str>) -> Option<String> {
    let taken = values(args);
    let mut found = None;
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if taken.contains(&index) {
            index += 1;
            continue;
        }
        if is_flag(word) {
            let (_, rest) = peel(word);
            if (word == "--resume" || rest == "-r") && args.get(index + 1).is_some_and(|next| !is_flag(next)) {
                index += 1;
            }
            index += 1;
            continue;
        }
        if !word.is_empty() && Some(word.as_str()) != resumed {
            found = Some(word.clone());
        }
        index += 1;
    }
    found
}

fn prompt_index(args: &[String]) -> Option<usize> {
    let taken = values(args);
    let mut found = None;
    let mut index = 0;
    while index < args.len() {
        if taken.contains(&index) {
            index += 1;
            continue;
        }
        let word = &args[index];
        if is_flag(word) {
            if word.contains('=') {
                index += 1;
                continue;
            }
            let Some(next) = args.get(index + 1) else {
                index += 1;
                continue;
            };
            let (_, rest) = peel(word);
            if word == "--resume" || rest == "-r" {
                index += if is_flag(next) { 1 } else { 2 };
                continue;
            }
            let head: String = rest.chars().take(2).collect();
            if rest.chars().count() > 2 && (glued(&rest, 'r') || KEPT_VALUE.contains(&head.as_str())) {
                index += 1;
                continue;
            }
            if (KEPT_BARE.contains(&word.as_str()) && word != "--remote-control" && word != "--rc") || PEELED.contains(&rest.as_str()) {
                index += 1;
                continue;
            }
            index += if !taken.contains(&(index + 1)) && !is_flag(next) { 2 } else { 1 };
            continue;
        }
        found = Some(index);
        index += 1;
    }
    found
}

fn with_piped_input(args: &[String], piped: &str) -> Vec<String> {
    if let Some(split) = separator(args) {
        let given = args[split + 1..].join(" ");
        let mut out = args[..split].to_vec();
        out.push("--".into());
        out.push(if given.is_empty() { piped.to_string() } else { format!("{given}\n{piped}") });
        return out;
    }
    if let Some(index) = prompt_index(args) {
        let mut out = args.to_vec();
        out[index] = format!("{}\n{piped}", args[index]);
        return out;
    }
    let mut out = args.to_vec();
    out.extend(["--".to_string(), piped.to_string()]);
    out
}

fn flag_values(args: &[String], flag: &str) -> Vec<(usize, String, String)> {
    let taken = values(args);
    let prefix = format!("{flag}=");
    let mut last = String::new();
    let mut found = Vec::new();
    for (index, word) in before_separator(args).iter().enumerate() {
        if !taken.contains(&index) {
            last = word.clone();
            if let Some(value) = word.strip_prefix(&prefix) {
                found.push((index, prefix.clone(), value.to_string()));
            }
        } else if last == flag || last.starts_with(&prefix) {
            found.push((index, String::new(), word.clone()));
        }
    }
    found
}

pub(crate) fn add_dirs(args: &[String]) -> Vec<String> {
    flag_values(args, "--add-dir").into_iter().map(|(_, _, value)| value).collect()
}

fn names_a_file(flag: &str, value: &str) -> bool {
    static INLINE_OBJECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^\s*\{.*\}\s*$").expect("valid pattern"));
    match flag {
        "--mcp-config" => {
            let value = value.trim();
            !value.is_empty() && serde_json::from_str::<serde_json::Value>(value).map_or(true, |parsed| parsed.is_null())
        }
        "--settings" | "--agents" => !value.is_empty() && !INLINE_OBJECT.is_match(value),
        _ => !value.is_empty() || flag.starts_with("--plugin-dir"),
    }
}

fn absolute(raw: &str, base: &str) -> Option<String> {
    if raw.contains('\0') {
        return None;
    }
    let value = raw.trim();
    let home = crate::platform::home_string();
    Some(if value.is_empty() {
        crate::node_path::resolve_from(base, ".")
    } else if value == "~" {
        crate::node_path::resolve_from(&home, ".")
    } else if let Some(rest) = value.strip_prefix("~/") {
        crate::node_path::resolve_from(&home, rest)
    } else {
        crate::node_path::resolve_from(base, value)
    })
}

fn add_dir_value(raw: &str, cwd: &Path, worktree: bool) -> String {
    if !crate::flags::on(ADD_DIR_GATE) {
        return raw.to_string();
    }
    let base = cwd.to_string_lossy();
    let Some(resolved) = absolute(raw, &base) else { return raw.to_string() };
    if worktree {
        return crate::sandbox::worktree_add_dir(Path::new(raw), cwd, Path::new(".")).to_string_lossy().into_owned();
    }
    if resolved == resolved.trim_end() {
        resolved
    } else {
        format!("{resolved}{}.", std::path::MAIN_SEPARATOR)
    }
}

pub(crate) fn absolute_paths(args: &[String], cwd: &Path) -> Vec<String> {
    static WORKTREE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(-w|--worktree(=|$))").expect("valid pattern"));
    let taken = values(args);
    let worktree = before_separator(args).iter().enumerate().any(|(index, word)| !taken.contains(&index) && WORKTREE.is_match(&peel(word).1));
    let base = cwd.to_string_lossy();
    let mut out = args.to_vec();
    for (index, prefix, value) in flag_values(args, "--add-dir") {
        out[index] = format!("{prefix}{}", add_dir_value(&value, cwd, worktree));
    }
    // Plugin roots are relative to the launch directory even when they start with "~/".
    for flag in ["--plugin-dir", "--plugin-dir-no-mcp"].into_iter().chain(HOME_PATH_FLAGS) {
        for (index, prefix, value) in flag_values(args, flag) {
            if names_a_file(flag, &value) {
                let value = if flag == "--mcp-config" { value.trim() } else { value.as_str() };
                out[index] = format!("{prefix}{}", crate::node_path::resolve_from(&base, value));
            }
        }
    }
    out
}

pub(crate) struct Rewritten {
    pub moved_worktree: bool,
    pub line: Vec<String>,
}

pub(crate) fn rewrite(typed: &[String], restricted: bool) -> Rewritten {
    let moved = if crate::flags::on("tengu_mossy_ember") { move_worktree_flag(typed) } else { typed.to_vec() };
    let split = if crate::flags::on("tengu_serene_hare") { split_value_lists(&moved) } else { moved.clone() };
    let line = if restricted {
        without_background(&std::iter::once("--restricted".to_string()).chain(split).collect::<Vec<_>>())
    } else {
        without_background(&split)
    };
    Rewritten { moved_worktree: moved != typed, line }
}

pub(crate) fn joined(line: &[String], piped: &str) -> Vec<String> {
    if piped.is_empty() { line.to_vec() } else { with_piped_input(line, piped) }
}

pub(crate) fn read_piped_input() -> String {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return String::new();
    }
    #[cfg(windows)]
    if crate::platform::disconnected_stdin(false).is_some() {
        eprintln!("warning: stdin is unreadable (EPIPE), proceeding without piped input");
        return String::new();
    }
    let (first_tx, first_rx) = std::sync::mpsc::channel::<std::io::Result<Vec<u8>>>();
    let (rest_tx, rest_rx) = std::sync::mpsc::channel::<std::io::Result<Vec<u8>>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut chunk = vec![0u8; 65536];
        match stdin.read(&mut chunk) {
            Ok(read) => {
                chunk.truncate(read);
                let ended = read == 0;
                if first_tx.send(Ok(chunk)).is_err() || ended {
                    return;
                }
            }
            Err(error) => {
                let _ = first_tx.send(Err(error));
                return;
            }
        }
        let mut rest = Vec::new();
        let _ = rest_tx.send(stdin.read_to_end(&mut rest).map(|_| rest));
    });
    let mut bytes = match first_rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(Ok(first)) => first,
        Ok(Err(error)) => {
            eprintln!("warning: stdin is unreadable ({error}), proceeding without piped input");
            return String::new();
        }
        Err(_) => return String::new(),
    };
    if !bytes.is_empty() {
        if let Ok(Ok(rest)) = rest_rx.recv() {
            bytes.extend(rest);
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut units = 0;
    let mut cut = text.len();
    for (index, c) in text.char_indices() {
        units += c.len_utf16();
        if units > STDIN_LIMIT {
            cut = index;
            break;
        }
    }
    if cut < text.len() {
        eprintln!("warning: piped stdin exceeds {STDIN_LIMIT} bytes, truncated");
    }
    let text = &text[..cut];
    text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(text).to_string()
}

pub(crate) fn launch_args(session_id: &str, args: &[String]) -> Vec<String> {
    let mut out = vec!["--session-id".to_string(), session_id.to_string()];
    out.extend(without_session_id(args));
    out
}

pub(crate) fn resume_flag_args(args: &[String]) -> Vec<String> {
    let head = before_separator(args);
    let mut out = without_resume(head);
    out.extend(args[head.len()..].iter().cloned());
    out
}

pub(crate) fn respawn_flags(args: &[String]) -> Vec<String> {
    without_resume(before_separator(args))
}

pub(crate) fn prompt_text(args: &[String]) -> String {
    if let Some(split) = separator(args) {
        return args[split + 1..].join(" ");
    }
    let resumed = resume_target(before_separator(args));
    last_positional(args, resumed.as_deref()).unwrap_or_default()
}

pub(crate) fn name(args: &[String]) -> Option<String> {
    let head = before_separator(args);
    let taken = values(head);
    let mut found = None;
    let mut index = 0;
    while index < head.len() {
        if taken.contains(&index) {
            index += 1;
            continue;
        }
        let word = &head[index];
        if word == "--name" || word == "-n" {
            if let Some(value) = head.get(index + 1) {
                found = Some(value.clone());
                index += 1;
            }
        } else if let Some(value) = word.strip_prefix("--name=") {
            found = Some(value.to_string());
        } else {
            let (peeled, rest) = peel(word);
            if rest.len() > 2 && rest.starts_with("-n") {
                found = Some(rest[2..].to_string());
            } else if !peeled.is_empty() && rest == "-n" {
                if let Some(value) = head.get(index + 1) {
                    found = Some(value.clone());
                    index += 1;
                }
            }
        }
        index += 1;
    }
    found
}

pub(crate) fn gives_session_id(args: &[String]) -> bool {
    let head = before_separator(args);
    let taken = values(head);
    head.iter().enumerate().any(|(index, word)| !taken.contains(&index) && (word == "--session-id" || word.starts_with("--session-id=")))
}

pub(crate) fn replies_on_resume(args: &[String]) -> bool {
    let head = before_separator(args);
    let taken = values(head);
    head.iter().enumerate().any(|(index, word)| !taken.contains(&index) && word == "--reply-on-resume")
}

fn restart_flags(args: &[String]) -> Vec<String> {
    let mut kept = Vec::new();
    let mut stripped = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if !word.starts_with('-') {
            stripped.push(word.clone());
            index += 1;
            continue;
        }
        let equals = word.find('=');
        let name = equals.map_or(word.as_str(), |at| &word[..at]);
        if equals.is_some() && !KEPT_VALUE.contains(&name) && KEPT_BARE.contains(&name) {
            kept.push(name.to_string());
            stripped.push(word.clone());
            index += 1;
            continue;
        }
        let has_next = index + 1 < args.len();
        let spaced = equals.is_none() && KEPT_VALUE.contains(&name);
        let keep = name != "-m" && if equals.is_none() { KEPT_BARE.contains(&name) || (spaced && has_next) } else { KEPT_VALUE.contains(&name) };
        let target = if keep { &mut kept } else { &mut stripped };
        target.push(word.clone());
        if spaced && has_next {
            index += 1;
            target.push(args[index].clone());
        }
        if !keep || (spaced && MULTI_VALUE.contains(&name)) {
            while args.get(index + 1).is_some_and(|next| !next.starts_with('-')) {
                index += 1;
                target.push(args[index].clone());
            }
        }
        index += 1;
    }
    if !stripped.is_empty() {
        crate::skills::debug_log_at("WARN", &format!("[jobs] stripped respawnFlags token(s) that a restart does not re-apply: {}", stripped.join(" ")));
    }
    last_of_each(&equals_form(&kept))
}

fn equals_form(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if !KEPT_VALUE.contains(&word.as_str()) {
            out.push(word.clone());
            index += 1;
            continue;
        }
        index += 1;
        let Some(value) = args.get(index) else {
            out.push(word.clone());
            break;
        };
        if !value.starts_with('-') {
            out.push(word.clone());
            out.push(value.clone());
        } else {
            out.push(format!("{}={value}", if word == "-n" { "--name" } else { word }));
            if MULTI_VALUE.contains(&word.as_str()) && args.get(index + 1).is_some_and(|next| !next.starts_with('-')) {
                out.push(word.clone());
            }
        }
        index += 1;
    }
    out
}

fn last_of_each(args: &[String]) -> Vec<String> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        let name = word.split_once('=').map_or(word.as_str(), |(name, _)| name).to_string();
        let mut tokens = vec![word.clone()];
        if !word.contains('=') && KEPT_VALUE.contains(&name.as_str()) && index + 1 < args.len() {
            index += 1;
            tokens.push(args[index].clone());
            if MULTI_VALUE.contains(&name.as_str()) {
                while args.get(index + 1).is_some_and(|next| !next.starts_with('-')) {
                    index += 1;
                    tokens.push(args[index].clone());
                }
            }
        }
        groups.push((name, tokens));
        index += 1;
    }
    let single = |name: &str| KEPT_VALUE.contains(&name) && !MULTI_VALUE.contains(&name) && !PLUGIN_SOURCES.contains(&name);
    let last: std::collections::HashMap<&str, usize> =
        groups.iter().enumerate().filter(|(_, (name, _))| single(name)).map(|(at, (name, _))| (name.as_str(), at)).collect();
    groups.iter().enumerate().filter(|(at, (name, _))| last.get(name.as_str()).is_none_or(|kept| kept == at)).flat_map(|(_, (_, tokens))| tokens.clone()).collect()
}

fn bypass_last(args: Vec<String>) -> Vec<String> {
    const BYPASS: &str = "--dangerously-skip-permissions";
    if !args.iter().any(|word| word == BYPASS) {
        return args;
    }
    let mut out: Vec<String> = args.into_iter().filter(|word| word != BYPASS).collect();
    out.push(BYPASS.to_string());
    out
}

fn wider_than_auto(flag: Option<&str>, value: &str) -> bool {
    matches!(flag, Some("--permission-mode" | "--inherit-permission-mode")) && matches!(value, "acceptEdits" | "bypassPermissions")
}

fn held_to_auto(args: Vec<String>) -> Vec<String> {
    let held = crate::runtime_env::var_os("CLAUDE_CODE_BRIDGE_CHILD_HELD_TO_AUTO").is_some_and(|value| !value.is_empty());
    if !held || !crate::flags::on("bot_protected_tengu_recursive_coral") {
        return args;
    }
    let kept: Vec<String> =
        args.into_iter().filter(|word| word != "--dangerously-skip-permissions" && word != "--allow-dangerously-skip-permissions").collect();
    kept.iter()
        .enumerate()
        .map(|(index, word)| {
            let mut parts = word.split('=');
            let flag = parts.next().unwrap_or_default();
            match parts.next() {
                Some(value) if wider_than_auto(Some(flag), value) => format!("{flag}=default"),
                Some(_) => word.clone(),
                None if wider_than_auto(index.checked_sub(1).map(|at| kept[at].as_str()), word) => "default".to_string(),
                None => word.clone(),
            }
        })
        .collect()
}

pub(crate) fn saved_respawn_flags(args: &[String]) -> Vec<String> {
    let kept = respawn_flags(args);
    let kept = if separator(args).is_some() { kept } else { flags_only(&kept) };
    bypass_last(held_to_auto(restart_flags(&kept)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn equals_paths_expand_before_dispatch_but_prompts_and_inline_json_do_not() {
        let mut args = words(&[
            "--settings=~/a.json", "--debug-file=~/my log", "--add-dir=~/src", "--mcp-config=~/servers",
            "--plugin-dir=~/plugin", "--plugin-dir-no-mcp=~/other", "--agents=~/a", "--system-prompt-file=~/p",
            "--append-system-prompt-file=~/app", "--append-subagent-system-prompt-file=~/sub",
            "--system-prompt=~/literal", "--settings={\"path\":\"~/literal\"}", "--settings=~other/a", "--", "--debug-file=~/literal",
        ]);
        expand_home_flags(&mut args, || "/home/test".into());
        assert_eq!(args, words(&[
            "--settings=/home/test/a.json", "--debug-file=/home/test/my log", "--add-dir=/home/test/src", "--mcp-config=/home/test/servers",
            "--plugin-dir=~/plugin", "--plugin-dir-no-mcp=~/other", "--agents=/home/test/a", "--system-prompt-file=/home/test/p",
            "--append-system-prompt-file=/home/test/app", "--append-subagent-system-prompt-file=/home/test/sub",
            "--system-prompt=~/literal", "--settings={\"path\":\"~/literal\"}", "--settings=~other/a", "--", "--debug-file=~/literal",
        ]));
    }

    #[test]
    fn bare_tilde_names_home_even_at_the_filesystem_root() {
        let mut args = words(&["--add-dir=~", "--settings=~/s.json", "--agents=~other", "--plugin-dir=~"]);
        expand_home_flags(&mut args, || "/".into());
        assert_eq!(args, words(&["--add-dir=/", "--settings=/s.json", "--agents=~other", "--plugin-dir=~"]));
    }

    #[test]
    fn plugin_roots_resolve_literal_tildes_against_the_launch_directory() {
        let mut args = words(&["--plugin-dir=~/p", "--plugin-dir-no-mcp=~/other"]);
        expand_home_flags(&mut args, || panic!("plugin paths do not consult HOME"));
        let cwd = if cfg!(windows) { r"C:\repo" } else { "/repo" };
        assert_eq!(absolute_paths(&args, Path::new(cwd)), [
            format!("--plugin-dir={}", Path::new(cwd).join("~").join("p").display()),
            format!("--plugin-dir-no-mcp={}", Path::new(cwd).join("~").join("other").display()),
        ]);
    }

    #[test]
    fn a_background_start_forwards_the_whole_line_with_paths_made_absolute() {
        let at = |unix: &str| match (cfg!(windows), unix.starts_with('/')) {
            (true, true) => format!("C:{}", unix.replace('/', "\\")),
            (true, false) => unix.replace('/', "\\"),
            (false, _) => unix.to_string(),
        };
        let spelled = |items: &[&str]| items.iter().map(|item| at(item)).collect::<Vec<_>>();
        let launch = std::path::PathBuf::from(at("/repo/app"));
        let typed = words(&[
            "--bg", "--add-dir", "../lib", "--add-dir=docs", "--settings", "s.json", "--mcp-config", " cfg.json ", "--permission-mode", "plan",
            "--model", "haiku", "--allowedTools", "Read", "Grep", "-w", "feat", "fix the build",
        ]);
        let rewritten = rewrite(&typed, false);
        assert!(!rewritten.moved_worktree);
        let line = absolute_paths(&rewritten.line, &launch);
        assert_eq!(
            line,
            spelled(&[
                "--add-dir", "/repo/lib", "--add-dir=./docs", "--settings", "/repo/app/s.json", "--mcp-config", "/repo/app/cfg.json",
                "--permission-mode", "plan", "--model", "haiku", "--allowedTools", "Read", "Grep", "-w", "feat", "fix the build",
            ])
        );
        assert_eq!(absolute_paths(&words(&["-w", "--add-dir", ".."]), &launch), spelled(&["-w", "--add-dir", "./"]));
        assert_eq!(
            absolute_paths(&words(&["--add-dir", "..", "docs", "--plugin-dir", ""]), &launch),
            spelled(&["--add-dir", "/repo", "/repo/app/docs", "--plugin-dir", "/repo/app"])
        );
        let inline = words(&["--settings", "{\"a\":1}", "--mcp-config", "{}", "--agents", " {\"x\":{}} "]);
        assert_eq!(absolute_paths(&inline, Path::new("/w")), inline);
        let args = launch_args("id", &words(&["--session-id", "x", "--model", "haiku", "--", "--session-id"]));
        assert_eq!(args, words(&["--session-id", "id", "--model", "haiku", "--", "--session-id"]));
        assert_eq!(prompt_text(&line), "fix the build");
    }

    #[test]
    fn a_tool_list_before_bg_is_split_so_the_prompt_stays_the_prompt() {
        let rewritten = rewrite(&words(&["--allowedTools", "Read", "--bg", "fix it"]), false);
        assert_eq!(rewritten.line, words(&["--allowedTools=Read", "fix it"]));
        assert_eq!(rewrite(&words(&["--disallowedTools", "Bash", "--bg", "go"]), false).line, words(&["--disallowedTools", "Bash", "go"]));
        assert_eq!(rewrite(&words(&["--bg", "go"]), true).line, words(&["--restricted", "go"]));
    }

    #[test]
    fn a_worktree_flag_in_front_of_a_flag_moves_behind_the_rest() {
        let rewritten = rewrite(&words(&["-w", "--bg", "#7"]), false);
        assert!(rewritten.moved_worktree);
        assert_eq!(rewritten.line, words(&["#7", "-w"]));
        assert!(!rewrite(&words(&["--bg", "-w", "#7"]), false).moved_worktree);
    }

    #[test]
    fn piped_input_joins_the_prompt_on_its_own_line() {
        let line = |typed: &[&str]| rewrite(&words(typed), false).line;
        assert_eq!(joined(&line(&["--bg", "fix", "--model", "haiku"]), "log"), words(&["fix\nlog", "--model", "haiku"]));
        assert_eq!(joined(&line(&["--bg", "--", "a", "b"]), "log"), words(&["--", "a b\nlog"]));
        assert_eq!(joined(&line(&["--bg", "--model", "haiku"]), "log"), words(&["--model", "haiku", "--", "log"]));
        assert_eq!(joined(&line(&["--bg", "fix"]), ""), words(&["fix"]));
    }

    #[test]
    fn the_job_keeps_only_the_flags_a_restart_re_applies() {
        let line = words(&[
            "--resume", "abc", "--fork-session", "-w", "feat", "--model", "haiku", "--model", "opus", "--dangerously-skip-permissions",
            "--add-dir", "/a", "/b", "--name", "-x", "--max-turns", "3", "fix it",
        ]);
        assert_eq!(
            respawn_flags(&line),
            words(&["-w", "feat", "--model", "haiku", "--model", "opus", "--dangerously-skip-permissions", "--add-dir", "/a", "/b", "--name", "-x", "--max-turns", "3", "fix it"])
        );
        assert_eq!(
            saved_respawn_flags(&line),
            words(&["--model", "opus", "--add-dir", "/a", "/b", "--name=-x", "--max-turns", "3", "--dangerously-skip-permissions"])
        );
        assert_eq!(prompt_text(&line), "fix it");
        assert_eq!(name(&line).as_deref(), Some("-x"));
        assert_eq!(respawn_flags(&words(&["-cp", "-rabc", "x"])), words(&["-p", "x"]));
    }
}
