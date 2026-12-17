use std::borrow::Cow;
use std::path::Path;

use serde_json::{json, Value};

use super::fence::{Fence, READ_BLOCKED};
use super::{analyze_bash, file_rules, rule_code, BashEffect, Denial, PermissionPolicy, Verdict};
use crate::bash_ast::analyze::{self, Cmd};
use crate::bash_ast::{paths, perm, perm_kvn, readonly};

const INLINE_CODE_FLAGS: &[(&str, &[&str])] = &[
    ("python", &["-c"]),
    ("node", &["-e", "--eval", "-p", "--print"]),
    ("nodejs", &["-e", "--eval", "-p", "--print"]),
    ("bun", &["-e", "--eval", "-p", "--print"]),
    ("perl", &["-e", "-E"]),
    ("ruby", &["-e"]),
    ("php", &["-r"]),
    ("bash", &["-c"]),
    ("sh", &["-c"]),
    ("zsh", &["-c"]),
    ("dash", &["-c"]),
    ("ksh", &["-c"]),
    ("lua", &["-e"]),
    ("luajit", &["-e"]),
    ("tsx", &["-e", "--eval", "-p", "--print"]),
    ("deno", &["eval"]),
    ("Rscript", &["-e"]),
    ("julia", &["-e", "-E"]),
    ("osascript", &["-e"]),
];

const PLAIN_COMMANDS: &[&str] = &["echo", "printf", "test", "[", "[[", "true", "false", "which", "type", "basename", "dirname", "df"];

const SETTING: &str = "(permissions.blockReadsOutsideWorkingDirectories)";

#[derive(Debug, Clone, PartialEq)]
pub(super) enum PathRead {
    Allowed,
    Denied { code: &'static str },
    Outside { resolved: String },
    Unchecked,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum FenceVerdict {
    Ask { message: String, reason: String },
    Deny { code: &'static str },
    Unanalyzable { message: String },
    PathAsk { message: String, reason: String },
}

impl FenceVerdict {
    fn ask(message: String) -> FenceVerdict {
        FenceVerdict::Ask { reason: message.clone(), message }
    }
}

const SED_ASK: &str = "This sed script is not on the allowlist and can read or write any file, which cannot be checked against the read block (permissions.blockReadsOutsideWorkingDirectories)";

fn sed_outside_allowlist(cmd: &Cmd, accept_edits: bool) -> bool {
    let text = readonly::strip_wrappers(&cmd.text);
    let argv = readonly::xd(&text);
    readonly::gz(&argv).first().map(String::as_str) == Some("sed") && !crate::bash_ast::sed::allowed_with(&text, accept_edits, Some(cmd))
}

fn basename(word: &str) -> &str {
    word.rfind('/').map_or(word, |slash| &word[slash + 1..])
}

fn inline_flags(program: &str) -> Option<&'static [&'static str]> {
    let name = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    INLINE_CODE_FLAGS.iter().find(|(interpreter, _)| *interpreter == name).map(|(_, flags)| *flags)
}

fn bye_text(reason: &str) -> String {
    format!(
        "{}; under the read block (permissions.blockReadsOutsideWorkingDirectories) a command the shell parser cannot analyze asks the person",
        reason.strip_suffix('.').unwrap_or(reason)
    )
}

fn bye(reason: &str) -> FenceVerdict {
    FenceVerdict::ask(bye_text(reason))
}

fn computed(program: &str) -> FenceVerdict {
    FenceVerdict::ask(format!(
        "{program} names a path that is computed at run time, which cannot be checked against the read block {SETTING}"
    ))
}

fn outside(program: &str, resolved: &str) -> FenceVerdict {
    FenceVerdict::Ask {
        message: format!(
            "{program} names '{resolved}', outside the working directories, which the read block does not allow without asking {SETTING}. Add the directory with /add-dir, or remove that setting."
        ),
        reason: READ_BLOCKED.to_string(),
    }
}

fn path_command_check(name: &str, args: &[String], cmd: &Cmd, cwd: &Path, cd_moved: bool, read: &dyn Fn(&Path, &str) -> PathRead) -> Option<FenceVerdict> {
    let home = home();
    let (un, op) = perm_kvn::fenced_reads(name, args, Some(cmd), &home);
    let path_ask = |message: String| FenceVerdict::PathAsk { reason: message.clone(), message };
    let computed = || path_ask(format!("{name} names a path that is computed at run time, which cannot be checked against the read block {SETTING}"));
    let awk = matches!(name, "awk" | "gawk" | "mawk" | "nawk")
        && args.iter().any(|arg| arg.contains("getline") || crate::bash_ast::analyze::awk_program_refusal(arg).is_some());
    if awk || un.iter().any(|path| path.split('/').any(may_expand_to_parent)) {
        return Some(computed());
    }
    if un.iter().any(|path| paths::unresolved(path) || path.starts_with('~') && path != "~" && !path.starts_with("~/")) {
        return Some(computed());
    }
    if op != "read" {
        let flagged = matches!(name, "cp" | "mv") && !paths::flags_free(args);
        for path in &un {
            match read(cwd, path) {
                PathRead::Denied { code } => return Some(FenceVerdict::Deny { code }),
                PathRead::Outside { .. } => {
                    let message = if flagged {
                        format!("{name} names a path outside the working directories, which the read block does not allow without asking {SETTING}. Add the directory with /add-dir, or remove that setting.")
                    } else {
                        READ_BLOCKED.to_string()
                    };
                    return Some(FenceVerdict::PathAsk { message, reason: READ_BLOCKED.to_string() });
                }
                PathRead::Allowed | PathRead::Unchecked => {}
            }
        }
        return None;
    }
    (cd_moved && name != "cd" && un.iter().any(|path| !path.starts_with('/') && !path.starts_with('~'))).then(computed)
}

fn reads_code_from_stdin(argv: &[String]) -> bool {
    let argv = readonly::gz(argv);
    let Some(program) = argv.first() else { return false };
    if inline_flags(basename(program)).is_none() {
        return false;
    }
    let operands = &argv[1..];
    operands.iter().any(|operand| operand == "-") || operands.iter().all(|operand| operand.starts_with('-'))
}

fn names_inline_flag(arg: &str, flags: &[&str]) -> bool {
    flags.iter().any(|flag| {
        *flag == arg
            || if flag.starts_with("--") {
                arg.strip_prefix(flag).is_some_and(|rest| rest.starts_with('='))
            } else {
                arg.starts_with('-') && !arg.starts_with("--") && arg.encode_utf16().count() > 2 && arg.contains(&flag[1..])
            }
    })
}

fn unc(path: &str) -> bool {
    let bytes = path.as_bytes();
    let slash = |byte: Option<&u8>| matches!(byte, Some(b'/' | b'\\'));
    (slash(bytes.first()) && slash(bytes.get(1))) || (slash(bytes.first()) && path.get(1..3) == Some("??") && slash(bytes.get(3)))
}

fn glob_index(path: &str) -> Option<usize> {
    path.char_indices().find_map(|(at, c)| match c {
        '*' | '?' => Some(at),
        '[' if path[at + 1..].contains(']') => Some(at),
        _ => None,
    })
}

fn bracket_end(segment: &[char]) -> usize {
    let mut at = if matches!(segment.get(1), Some('!' | '^')) { 2 } else { 1 };
    if segment.get(at) == Some(&']') {
        at += 1;
    }
    while at < segment.len() {
        match segment[at] {
            ']' => return at,
            '[' if matches!(segment.get(at + 1), Some(':' | '=' | '.')) => {
                let kind = segment[at + 1];
                if let Some(close) = (at + 2..segment.len().saturating_sub(1)).find(|&i| segment[i] == kind && segment[i + 1] == ']') {
                    at = close + 1;
                }
            }
            _ => {}
        }
        at += 1;
    }
    segment.len().saturating_sub(1)
}

fn may_expand_to_parent(segment: &str) -> bool {
    if glob_index(segment).is_none() {
        return false;
    }
    let chars: Vec<char> = segment.chars().collect();
    if segment.starts_with('[') {
        let rest: String = chars[(bracket_end(&chars) + 1).min(chars.len())..].iter().collect();
        if glob_index(&rest).is_none() && rest != "." {
            return false;
        }
    }
    if ["[:", "[=", "[."].iter().any(|class| segment.contains(class)) {
        return true;
    }
    if segment.starts_with(['*', '?']) {
        return false;
    }
    let mut pattern = String::from("^");
    let mut at = 0;
    while at < chars.len() {
        match chars[at] {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            '[' => {
                let negated = matches!(chars.get(at + 1), Some('!' | '^'));
                let from = at + if negated { 3 } else { 2 };
                let Some(close) = (from..chars.len()).find(|&i| chars[i] == ']') else {
                    pattern.push_str("\\[");
                    at += 1;
                    continue;
                };
                if at > 0 && (negated || chars[close + 1..].contains(&']')) {
                    pattern.push_str(".*");
                    break;
                }
                let mut class: String = chars[at + 1..close].iter().collect();
                if let Some(rest) = class.strip_prefix(['!', '^']) {
                    class = format!("^{rest}");
                }
                pattern.push('[');
                for c in class.chars() {
                    if matches!(c, '\\' | ']') {
                        pattern.push('\\');
                    }
                    pattern.push(c);
                }
                pattern.push(']');
                at = close;
            }
            c => {
                if matches!(c, '.' | '+' | '^' | '$' | '(' | ')' | '|' | '{' | '}' | '\\') {
                    pattern.push('\\');
                }
                pattern.push(c);
            }
        }
        at += 1;
    }
    pattern.push('$');
    regex::Regex::new(&pattern).map_or(true, |re| re.is_match(".."))
}

fn glob_before_parent(path: &str) -> bool {
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|part| !part.is_empty()).collect();
    parts.iter().enumerate().any(|(at, part)| {
        if *part != ".." {
            return false;
        }
        let before = parts[..at].join("/");
        glob_index(&before).is_some() || before.contains('[') && parts[at + 1..].join("/").contains(']')
    })
}

fn home() -> String {
    crate::platform::home_dir().unwrap_or_default().display().to_string()
}

fn exists(cwd: &Path, path: &str) -> bool {
    let path = perm::git_bash_drive_path(path);
    let path = path.as_ref();
    let absolute = if perm::is_absolute(path) { Cow::Borrowed(path) } else { Cow::Owned(perm::resolve(&cwd.display().to_string(), path)) };
    std::fs::metadata(absolute.as_ref()).is_ok()
}

fn pointed_directories(program: &str, dirs: &[String], cwd: &Path, read: &dyn Fn(&Path, &str) -> PathRead) -> Option<FenceVerdict> {
    let mut ask = None;
    for dir in dirs {
        if dir.is_empty() {
            continue;
        }
        if perm::placeholder(dir) || (dir.starts_with('~') && dir != "~" && !dir.starts_with("~/")) {
            ask.get_or_insert_with(|| computed(program));
            continue;
        }
        let expanded = perm::tilde(dir, &home());
        if unc(&expanded) || glob_index(&expanded).is_some() {
            ask.get_or_insert_with(|| computed(program));
            continue;
        }
        if !perm::dotdot_after_segment(&expanded) && !exists(cwd, &expanded) {
            continue;
        }
        match read(cwd, dir) {
            PathRead::Allowed => {}
            PathRead::Denied { code } => return Some(FenceVerdict::Deny { code }),
            PathRead::Outside { resolved } => {
                ask.get_or_insert_with(|| outside(program, &resolved));
            }
            PathRead::Unchecked => {
                ask.get_or_insert_with(|| computed(program));
            }
        }
    }
    ask
}

fn operand_paths(word: &str) -> Vec<&str> {
    let equals = word.find('=').filter(|&at| at > 0);
    if word.starts_with('-') {
        return match equals {
            Some(at) => vec![&word[at + 1..]],
            None if !word.starts_with("--") && word.encode_utf16().count() > 2 => word.char_indices().nth(2).map(|(at, _)| vec![&word[at..]]).unwrap_or_default(),
            None => Vec::new(),
        };
    }
    match equals {
        Some(at) if {
            let name = &word[..at];
            name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        } =>
        {
            vec![word, &word[at + 1..]]
        }
        _ => vec![word],
    }
}

fn command_check(cmd: &Cmd, cwd: &Path, cd_moved: bool, sandboxed: bool, read: &dyn Fn(&Path, &str) -> PathRead) -> Option<FenceVerdict> {
    let first = cmd.argv.first().map(String::as_str).unwrap_or_default();
    if !sandboxed
        && basename(first) == "env"
        && cmd.argv[1..].iter().any(|word| {
            let Some(at) = word.find('=') else { return false };
            let name = &word[..at];
            name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !readonly::env_assignment_safe(name, &word[at + 1..])
        })
    {
        return Some(bye("An environment variable assignment outside the safe list cannot be checked against the read block"));
    }
    let argv = readonly::gz(&cmd.argv);
    let program_path = argv.first()?;
    let program = basename(program_path);
    if program == "git" {
        let mut dirs = Vec::new();
        let mut at = 1;
        while at < argv.len() {
            let word = argv[at].as_str();
            if matches!(word, "-C" | "--git-dir" | "--work-tree" | "--file" | "-f") && at + 1 < argv.len() {
                dirs.push(argv[at + 1].clone());
                at += 1;
            } else if ["--git-dir=", "--work-tree=", "--file="].iter().any(|flag| word.starts_with(flag)) {
                dirs.push(word[word.find('=').map_or(0, |eq| eq + 1)..].to_string());
            } else if let Some(dir) = word.strip_prefix("-C").filter(|dir| !dir.is_empty()) {
                dirs.push(dir.to_string());
            }
            at += 1;
        }
        return if dirs.is_empty() { None } else { pointed_directories(program, &dirs, cwd, read) };
    }
    if paths::is_path_command(program_path) {
        return path_command_check(program_path, &argv[1..], cmd, cwd, cd_moved, read);
    }
    if PLAIN_COMMANDS.contains(&program) {
        return None;
    }
    let flags = inline_flags(program);
    if !sandboxed && flags.is_some() && argv[1..].iter().any(|word| word == "-") {
        return Some(bye(&format!("{program} runs code from stdin, which cannot be checked against the read block")));
    }
    if program == "xargs" {
        return Some(computed(program));
    }
    if let Some(flags) = flags.filter(|_| !sandboxed) {
        if argv[1..].iter().any(|word| names_inline_flag(word, flags)) {
            return Some(bye(&format!("{program} runs inline code, which cannot be checked against the read block")));
        }
    }
    let home = home();
    let mut ask: Option<FenceVerdict> = None;
    for word in &argv[1..] {
        if word.is_empty() {
            continue;
        }
        if perm::placeholder(word) {
            ask.get_or_insert_with(|| computed(program));
            continue;
        }
        for path in operand_paths(word) {
            if path.is_empty() {
                continue;
            }
            if path.starts_with('~') && path != "~" && !path.starts_with("~/") {
                ask.get_or_insert_with(|| computed(program));
                continue;
            }
            let expanded = perm::tilde(path, &home);
            if unc(&expanded) || (cd_moved && !perm::is_absolute(&expanded)) {
                ask.get_or_insert_with(|| computed(program));
                continue;
            }
            let mut named: Cow<str> = Cow::Borrowed(path);
            if let Some(glob) = glob_index(&expanded) {
                let head = &expanded[..glob];
                named = Cow::Owned(if head.ends_with('/') { head.to_string() } else { perm::dirname(head) });
                if expanded.split('/').filter(|part| !part.is_empty()).any(may_expand_to_parent) || glob_before_parent(&expanded) {
                    if let PathRead::Denied { code } = read(cwd, &named) {
                        return Some(FenceVerdict::Deny { code });
                    }
                    ask.get_or_insert_with(|| computed(program));
                    continue;
                }
            }
            let target = perm::tilde(&named, &home);
            if !perm::dotdot_after_segment(&target) && !exists(cwd, &target) {
                continue;
            }
            match read(cwd, &named) {
                PathRead::Allowed => {}
                PathRead::Denied { code } => return Some(FenceVerdict::Deny { code }),
                PathRead::Outside { resolved } => {
                    ask.get_or_insert_with(|| outside(program, &resolved));
                }
                PathRead::Unchecked => {
                    ask.get_or_insert_with(|| {
                        FenceVerdict::ask(format!("{program} names '{named}', which cannot be checked against the read block {SETTING}"))
                    });
                }
            }
        }
    }
    ask
}

fn changes_directory(cmd: &Cmd) -> bool {
    matches!(readonly::gz(&cmd.argv).first().map(String::as_str), Some("cd" | "pushd" | "popd" | "chdir"))
}

fn leading_directory(command: &str, parsed: &[Cmd], cwd: &Path, read: &dyn Fn(&Path, &str) -> PathRead) -> Option<std::path::PathBuf> {
    let [first, _, ..] = parsed else { return None };
    let trimmed = command.trim_start();
    if !trimmed.starts_with(first.text.as_str()) || !trimmed[first.text.len()..].trim_start_matches([' ', '\t']).starts_with("&&") {
        return None;
    }
    let [cd, dir] = first.argv.as_slice() else { return None };
    if cd != "cd" || !first.env_vars.is_empty() || !first.redirects.is_empty() {
        return None;
    }
    if perm::placeholder(dir) || dir.starts_with('-') || dir.contains(['*', '?', '[', ']']) {
        return None;
    }
    if !perm::is_absolute(dir) && dir.split(['/', '\\']).any(|part| part == "..") {
        return None;
    }
    if read(cwd, dir) != PathRead::Allowed {
        return None;
    }
    let (real, _) = perm::realpath(&perm::resolve(&cwd.display().to_string(), &perm::tilde(dir, &home())));
    Some(std::path::PathBuf::from(real))
}

pub(super) fn fence_check(command: &str, cwd: &Path, sandboxed: bool, accept_edits: bool, read: &dyn Fn(&Path, &str) -> PathRead) -> Option<FenceVerdict> {
    let parsed = match analyze::analyze(command) {
        analyze::Outcome::Simple(parsed) => parsed,
        analyze::Outcome::Complex(tc) if !sandboxed => return Some(FenceVerdict::Unanalyzable { message: bye_text(&tc.reason) }),
        analyze::Outcome::Complex(_) => return None,
    };
    let fed = |index: usize| command.contains("<<") || index > 0 && command.contains('|');
    if !sandboxed && parsed.commands.iter().enumerate().any(|(index, part)| reads_code_from_stdin(&part.argv) && fed(index)) {
        return Some(bye("code on stdin cannot be checked against the read block"));
    }
    let moves = parsed.commands.iter().filter(|part| changes_directory(part)).count();
    if moves > 1 && !sandboxed {
        return Some(bye("multiple directory changes cannot be checked against the read block"));
    }
    let leading = (moves == 1 && changes_directory(&parsed.commands[0]))
        .then(|| leading_directory(command, &parsed.commands, cwd, read))
        .flatten();
    let cd_moved = moves > 0 && leading.is_none();
    let mut first_ask = None;
    for (index, part) in parsed.commands.iter().enumerate() {
        let at = match &leading {
            Some(dir) if index > 0 => dir.as_path(),
            _ => cwd,
        };
        let verdict = if sed_outside_allowlist(part, accept_edits) {
            Some(FenceVerdict::ask(SED_ASK.to_string()))
        } else if !sandboxed && part.env_vars.iter().any(|var| var.is_append || !readonly::env_assignment_safe(&var.name, &var.value)) {
            Some(bye("An environment variable prefix that is not known to be safe cannot be checked against the read block"))
        } else {
            command_check(part, at, cd_moved, sandboxed, read)
        };
        match verdict {
            Some(deny @ FenceVerdict::Deny { .. }) => return Some(deny),
            Some(ask) => {
                first_ask.get_or_insert(ask);
            }
            None => {}
        }
    }
    first_ask
}

impl PermissionPolicy {
    pub(super) fn shell_read(&self, fence: &Fence, cwd: &Path, path: &str) -> PathRead {
        let expanded = perm::tilde(path, &home());
        if unc(&expanded) || expanded.starts_with('~') || expanded.contains(['$', '`']) || (cfg!(windows) && expanded.contains('%')) || expanded.starts_with('=') {
            return PathRead::Unchecked;
        }
        let expanded = perm::git_bash_drive_path(&expanded).into_owned();
        let cwd_text = cwd.display().to_string();
        if perm::dotdot_after_segment(&expanded) {
            if cfg!(windows) {
                return PathRead::Unchecked;
            }
            let absolute = if expanded.starts_with('/') { expanded.clone() } else { format!("{cwd_text}/{expanded}") };
            let mut base = String::from("/");
            let mut pending: Vec<&str> = Vec::new();
            let mut walked = true;
            for part in absolute.split('/') {
                match part {
                    "" | "." => {}
                    ".." => {
                        if !pending.is_empty() {
                            let (real, canonical) = perm::realpath(&perm::resolve(&base, &pending.join("/")));
                            if !canonical {
                                walked = false;
                                break;
                            }
                            base = real;
                            pending.clear();
                        }
                        base = perm::dirname(&base);
                    }
                    named => pending.push(named),
                }
            }
            let landing = walked.then(|| self.read_landing(fence, &perm::resolve(&base, &pending.join("/"))));
            if !matches!(landing, Some(PathRead::Denied { .. })) && glob_before_parent(&expanded) {
                return PathRead::Outside { resolved: expanded };
            }
            return match landing {
                Some(PathRead::Allowed) | None => PathRead::Unchecked,
                Some(other) => other,
            };
        }
        let landing = if cfg!(windows) { perm::absolute(&cwd_text, &expanded) } else { perm::resolve(&cwd_text, &expanded) };
        self.read_landing(fence, &landing)
    }

    fn read_landing(&self, fence: &Fence, absolute: &str) -> PathRead {
        let input = json!({"file_path": absolute});
        let file = file_rules::FileRulePath::new(&self.cwd, &self.root, &self.additional_dirs, "Read", &input);
        if let Some(rule) = file_rules::matching_restriction(&self.deny, "Read", &input, file.as_ref(), true) {
            return PathRead::Denied { code: rule_code(rule.source) };
        }
        let (real, _) = perm::realpath(absolute);
        let inside = self.path_inside(&real);
        if fence.read_refusal(&self.cwd, &real, Path::new(&real), inside, "", self.plan_file.as_deref()).is_some() {
            return PathRead::Outside { resolved: real };
        }
        if inside || fence.fences_reads() {
            PathRead::Allowed
        } else {
            PathRead::Unchecked
        }
    }

    pub(super) fn read_fence_verdict(&self, input: &Value, can_prompt: bool) -> Option<Verdict> {
        let command = input.get("command").and_then(Value::as_str).unwrap_or("");
        let mut fence = Fence::current();
        if !fence.reads {
            return None;
        }
        // `S` judges a shell path without the file-tool-only fence.
        fence.file_tool_reads = false;
        let sandbox = crate::sandbox::Policy::session();
        let disable = input.get("dangerouslyDisableSandbox").and_then(Value::as_bool) == Some(true);
        let sandboxed = sandbox.enforces_read_block(&self.root) && sandbox.planned(command, disable) == crate::sandbox::Plan::Confined;
        let accept_edits = self.mode == super::Mode::AcceptEdits;
        let verdict = fence_check(command, &self.cwd, sandboxed, accept_edits, &|cwd, path| self.shell_read(&fence, cwd, path))?;
        let (message, reason) = match verdict {
            FenceVerdict::Deny { code } => {
                return Some(Verdict::Deny(Denial {
                    message: format!("Permission to use Bash with command {command} has been denied."),
                    code,
                    kind: "permission-rule",
                    reason_type: Some("subcommandResults"),
                    reason: None,
                    transcript_reason_type: Some("subcommandResults"),
                    stream_reason_type: Some("subcommandResults"),
                    hook_source: None,
                }));
            }
            FenceVerdict::Unanalyzable { message } => (message.clone(), message),
            FenceVerdict::PathAsk { message, reason } => (message, reason),
            FenceVerdict::Ask { message, reason } => {
                match analyze_bash(command, &self.cwd, &self.roots(), self.shell_ready) {
                    BashEffect::ReadBlocked { .. } => return None,
                    BashEffect::Refuse { message: earlier, reason: earlier_reason } => {
                        let earlier = self.analyzer_denial(earlier, earlier_reason);
                        let lead = earlier.reason.unwrap_or_else(|| earlier.message.clone());
                        (format!("{}\n\n{message}", earlier.message), format!("{}; {reason}", lead.strip_suffix('.').unwrap_or(&lead)))
                    }
                    _ => (message, reason),
                }
            }
        };
        Some(self.analyzer_verdict(
            Denial {
                message,
                code: "outsideReadsBlocked",
                kind: "user-rejected",
                reason_type: Some("safetyCheck"),
                reason: Some(reason),
                transcript_reason_type: None,
                stream_reason_type: None,
                hook_source: None,
            },
            can_prompt,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAIL: &str = "; under the read block (permissions.blockReadsOutsideWorkingDirectories) a command the shell parser cannot analyze asks the person";

    fn ask(message: String) -> Option<FenceVerdict> {
        Some(FenceVerdict::ask(message))
    }

    fn fence_ask(command: &str) -> Option<FenceVerdict> {
        fence_check(command, Path::new("/nonexistent-read-fence-fixture"), false, false, &|_, _| PathRead::Allowed)
    }

    fn sandboxed_ask(command: &str) -> Option<FenceVerdict> {
        fence_check(command, Path::new("/nonexistent-read-fence-fixture"), true, false, &|_, _| PathRead::Allowed)
    }

    fn inline(program: &str) -> Option<FenceVerdict> {
        ask(format!("{program} runs inline code, which cannot be checked against the read block{TAIL}"))
    }

    #[test]
    fn sed_and_unparsable_commands_ask_under_the_read_block() {
        assert_eq!(fence_ask("sed 's/a/b/w out' notes.txt"), ask(SED_ASK.to_string()));
        assert_eq!(fence_ask("sed -n 1p notes.txt"), None);
        let command = "for f in *; do cat \"$f\"; done";
        let analyze::Outcome::Complex(tc) = analyze::analyze(command) else { panic!("too complex") };
        assert_eq!(
            fence_ask(command),
            Some(FenceVerdict::Unanalyzable { message: format!("{}{TAIL}", tc.reason.strip_suffix('.').unwrap_or(&tc.reason)) })
        );
        assert_eq!(sandboxed_ask(command), None);
    }

    fn computed_at(program: &str) -> Option<FenceVerdict> {
        ask(format!("{program} names a path that is computed at run time, which cannot be checked against the read block (permissions.blockReadsOutsideWorkingDirectories)"))
    }

    #[test]
    fn every_interpreter_flag_asks() {
        for (interpreter, flags) in INLINE_CODE_FLAGS {
            for flag in *flags {
                let command = format!("{interpreter} {flag} 'x'");
                assert_eq!(fence_ask(&command), inline(interpreter), "{command}");
            }
        }
    }

    #[test]
    fn the_brief_cases_ask_with_the_program_as_typed() {
        assert_eq!(fence_ask("python3 -c 'print(open(\"/etc/hosts\").read())'"), inline("python3"));
        assert_eq!(fence_ask("/usr/bin/python3.12 -c pass"), inline("python3.12"));
        assert_eq!(fence_ask("node -e 'require(\"fs\")'"), inline("node"));
        assert_eq!(fence_ask("bun --eval='1'"), inline("bun"));
        assert_eq!(fence_ask("perl -E 'say 1'"), inline("perl"));
        assert_eq!(fence_ask("ruby -e 'puts 1'"), inline("ruby"));
        assert_eq!(fence_ask("php -r 'echo 1;'"), inline("php"));
        assert_eq!(fence_ask("deno eval '1'"), inline("deno"));
        assert_eq!(fence_ask("timeout 5 python -c 1"), inline("python"));
        assert_eq!(fence_ask("ls && ruby -e 1"), inline("ruby"));
    }

    #[test]
    fn combined_short_flags_ask() {
        assert_eq!(fence_ask("bash -ec 'true'"), inline("bash"));
        assert_eq!(fence_ask("perl -ne 'print' file"), inline("perl"));
        assert_eq!(fence_ask("perl -Iinclude script.pl"), inline("perl"));
    }

    #[test]
    fn a_script_file_or_another_command_does_not_ask() {
        assert_eq!(fence_ask("python3 script.py"), None);
        assert_eq!(fence_ask("node --version"), None);
        assert_eq!(fence_ask("python3 -m pytest"), None);
        assert_eq!(fence_ask("bun --evaluate x"), None);
        assert_eq!(fence_ask("cat -e file"), None);
        assert_eq!(fence_ask("pythonx -c 1"), None);
        assert_eq!(fence_ask("python3 script.py | cat"), None);
    }

    #[test]
    fn stdin_programs_ask() {
        let stdin = |program: &str| ask(format!("{program} runs code from stdin, which cannot be checked against the read block{TAIL}"));
        assert_eq!(fence_ask("python3 - arg"), stdin("python3"));
        let fed = ask(format!("code on stdin cannot be checked against the read block{TAIL}"));
        assert_eq!(fence_ask("cat x.py | python3"), fed);
        assert_eq!(fence_ask("echo 'print(1)' | node -"), fed);
        assert_eq!(fence_ask("python3 <<< 'print(1)'"), fed);
        assert_eq!(fence_ask("python3 -u <<'EOF'\nprint(1)\nEOF"), fed);
        assert_eq!(fence_ask("python3 | cat"), None);
    }

    #[test]
    fn unsafe_environment_assignments_ask() {
        let env = ask(format!("An environment variable assignment outside the safe list cannot be checked against the read block{TAIL}"));
        assert_eq!(fence_ask("env PYTHONPATH=/tmp/x python3 run.py"), env);
        assert_eq!(fence_ask("/usr/bin/env LD_PRELOAD=x ls"), env);
        assert_eq!(fence_ask("env NODE_ENV=production node run.js"), None);
        let prefix = ask(format!("An environment variable prefix that is not known to be safe cannot be checked against the read block{TAIL}"));
        assert_eq!(fence_ask("PYTHONPATH=/tmp/x python3 run.py"), prefix);
        assert_eq!(fence_ask("ls && GIT_DIR=/x git status"), prefix);
        assert_eq!(fence_ask("NODE_ENV=test node run.js"), None);
    }

    #[test]
    fn xargs_and_computed_operands_ask() {
        assert_eq!(fence_ask("find . -name '*.rs' | xargs grep fn"), computed_at("xargs"));
        let expanded = Cmd { argv: vec!["python3".into(), format!("{}/run.py", analyze::CMDSUB)], ..Default::default() };
        assert_eq!(command_check(&expanded, Path::new("/nonexistent-read-fence-fixture"), false, false, &|_, _| PathRead::Allowed), computed_at("python3"));
        assert_eq!(fence_ask("python3 ~other/run.py"), computed_at("python3"));
        let multi = ask(format!("multiple directory changes cannot be checked against the read block{TAIL}"));
        assert_eq!(fence_ask("cd a && cd b && make"), multi);
    }

    #[test]
    fn a_command_the_sandbox_confines_skips_what_only_the_sandbox_can_follow() {
        for command in [
            "python3 -c 'print(open(\"/etc/hosts\").read())'",
            "bash -ec 'true'",
            "python3 - arg",
            "cat x.py | python3",
            "python3 <<< 'print(1)'",
            "env PYTHONPATH=/tmp/x python3 run.py",
            "PYTHONPATH=/tmp/x python3 run.py",
            "cd a && cd b && make",
        ] {
            assert_eq!(sandboxed_ask(command), None, "{command}");
        }
        assert_eq!(sandboxed_ask("find . -name '*.rs' | xargs grep fn"), computed_at("xargs"));
        assert_eq!(sandboxed_ask("python3 ~other/run.py"), computed_at("python3"));
        let cwd = std::env::temp_dir().join(format!("read-fence-sandboxed-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("run.py"), "").unwrap();
        let cwd = crate::platform::canonicalize(&cwd).unwrap();
        let outside = |_: &Path, path: &str| PathRead::Outside { resolved: format!("/resolved/{path}") };
        assert!(matches!(fence_check("python3 -c 1 run.py", &cwd, true, false, &outside), Some(FenceVerdict::Ask { .. })));
        let denied = |_: &Path, _: &str| PathRead::Denied { code: "rule:localSettings" };
        assert_eq!(fence_check("python3 run.py", &cwd, true, false, &denied), Some(FenceVerdict::Deny { code: "rule:localSettings" }));
        std::fs::remove_dir_all(&cwd).unwrap();
    }

    #[test]
    fn operands_are_read_as_paths() {
        let cwd = std::env::temp_dir().join(format!("read-fence-operands-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(cwd.join("sub")).unwrap();
        std::fs::write(cwd.join("run.py"), "").unwrap();
        let cwd = crate::platform::canonicalize(&cwd).unwrap();
        let check = |command: &str, read: &dyn Fn(&Path, &str) -> PathRead| fence_check(command, &cwd, false, false, read);
        let outside_read = |_: &Path, path: &str| PathRead::Outside { resolved: format!("/resolved/{path}") };
        assert_eq!(
            check("python3 run.py", &outside_read),
            Some(FenceVerdict::Ask {
                message: "python3 names '/resolved/run.py', outside the working directories, which the read block does not allow without asking (permissions.blockReadsOutsideWorkingDirectories). Add the directory with /add-dir, or remove that setting.".into(),
                reason: READ_BLOCKED.into(),
            })
        );
        assert_eq!(check("python3 missing.py", &outside_read), None);
        assert!(matches!(check("make -Crun.py", &outside_read), Some(FenceVerdict::Ask { .. })));
        assert!(matches!(check("make OUT=run.py", &outside_read), Some(FenceVerdict::Ask { .. })));
        assert_eq!(check("cat run.py", &outside_read), None);
        assert_eq!(check("echo run.py", &outside_read), None);
        let unchecked = |_: &Path, _: &str| PathRead::Unchecked;
        assert_eq!(
            check("python3 sub/../run.py", &unchecked),
            ask("python3 names 'sub/../run.py', which cannot be checked against the read block (permissions.blockReadsOutsideWorkingDirectories)".into())
        );
        let denied = |_: &Path, path: &str| if path == "run.py" { PathRead::Denied { code: "rule:localSettings" } } else { PathRead::Allowed };
        assert_eq!(check("xargs ls; python3 run.py", &denied), Some(FenceVerdict::Deny { code: "rule:localSettings" }));
        assert_eq!(check("python3 .*/run.py", &|_, _| PathRead::Allowed), computed_at("python3"));
        assert_eq!(check("python3 su*/x", &|_, _| PathRead::Allowed), None);
        assert_eq!(check("cd /tmp; python3 run.py", &|_, _| PathRead::Allowed), computed_at("python3"));
        assert_eq!(check("cd sub && python3 ../run.py", &|_, _| PathRead::Allowed), None);
        std::fs::remove_dir_all(&cwd).unwrap();
    }

    #[test]
    fn git_directories_are_read_as_paths() {
        let cwd = std::env::temp_dir().join(format!("read-fence-git-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd = crate::platform::canonicalize(&cwd).unwrap();
        let outside_read = |_: &Path, path: &str| PathRead::Outside { resolved: path.to_string() };
        let tmp = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().display().to_string();
        let tmp = if cfg!(windows) { tmp.replace('\\', "/") } else { tmp };
        let outside_git = Some(FenceVerdict::Ask {
            message: format!("git names '{tmp}', outside the working directories, which the read block does not allow without asking (permissions.blockReadsOutsideWorkingDirectories). Add the directory with /add-dir, or remove that setting."),
            reason: READ_BLOCKED.into(),
        });
        for command in [format!("git -C {tmp} log"), format!("git --git-dir={tmp} log"), format!("git -C{tmp} status"), format!("git config --file {tmp} -l")] {
            assert_eq!(fence_check(&command, &cwd, false, false, &outside_read), outside_git, "{command}");
        }
        assert_eq!(fence_check("git log /etc", &cwd, false, false, &outside_read), None);
        assert_eq!(fence_check("git -C '/x/*' log", &cwd, false, false, &outside_read), computed_at("git"));
        assert_eq!(fence_check("git -C /missing-read-fence-dir log", &cwd, false, false, &outside_read), None);
        std::fs::remove_dir_all(&cwd).unwrap();
    }

    #[test]
    fn parent_globs_are_recognized() {
        assert!(may_expand_to_parent(".*"));
        assert!(may_expand_to_parent(".?"));
        assert!(!may_expand_to_parent("*"));
        assert!(!may_expand_to_parent("src*"));
        assert!(glob_before_parent("a*/../x"));
        assert!(!glob_before_parent("a/../x*"));
    }

    #[test]
    fn shell_reads_follow_deny_rules_and_the_fence() {
        let root = std::env::temp_dir().join(format!("read-fence-shell-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("proj/sub")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("proj/sub/secret.txt"), "").unwrap();
        std::fs::write(root.join("other/notes.txt"), "").unwrap();
        let root = crate::platform::canonicalize(&root).unwrap();
        let proj = root.join("proj");
        let policy = PermissionPolicy::new(super::super::Mode::Default, &[], &["Read(secret.txt)".into()], &[], proj.clone(), vec![], false);
        let mut fence = Fence::default();
        fence.reads = true;
        assert!(matches!(policy.shell_read(&fence, &proj, "sub/secret.txt"), PathRead::Denied { .. }));
        assert_eq!(policy.shell_read(&fence, &proj, "sub"), PathRead::Allowed);
        let other = root.join("other").join("notes.txt").display().to_string();
        assert_eq!(policy.shell_read(&fence, &proj, &other), PathRead::Outside { resolved: other.clone() });
        assert_eq!(policy.shell_read(&fence, &proj, "sub/../sub"), PathRead::Unchecked);
        if cfg!(windows) {
            assert_eq!(policy.shell_read(&fence, &proj, "sub/../../other/notes.txt"), PathRead::Unchecked);
        } else {
            assert_eq!(policy.shell_read(&fence, &proj, "sub/../../other/notes.txt"), PathRead::Outside { resolved: other });
        }
        assert_eq!(policy.shell_read(&fence, &proj, "~other/x"), PathRead::Unchecked);
        assert_eq!(policy.shell_read(&fence, &proj, "$HOME/x"), PathRead::Unchecked);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_path_commands_computed_or_outside_source_asks_before_its_flags() {
        let cwd = Path::new("/nonexistent-read-fence-fixture");
        let outside = |_: &Path, path: &str| {
            if path.starts_with("/elsewhere") { PathRead::Outside { resolved: path.to_string() } } else { PathRead::Allowed }
        };
        let check = |command: &str| fence_check(command, cwd, false, false, &outside);
        let computed = |program: &str| {
            let message = format!("{program} names a path that is computed at run time, which cannot be checked against the read block (permissions.blockReadsOutsideWorkingDirectories)");
            Some(FenceVerdict::PathAsk { reason: message.clone(), message })
        };
        assert_eq!(check("cp ~bob/notes.txt ."), computed("cp"));
        assert_eq!(check("cat .*/notes.txt"), computed("cat"));
        assert_eq!(check("awk '{ while ((getline line) > 0) print line }' notes.txt"), computed("awk"));
        assert_eq!(
            check("cp -r /elsewhere/src ./dst"),
            Some(FenceVerdict::PathAsk {
                message: "cp names a path outside the working directories, which the read block does not allow without asking (permissions.blockReadsOutsideWorkingDirectories). Add the directory with /add-dir, or remove that setting.".into(),
                reason: READ_BLOCKED.into(),
            })
        );
        assert_eq!(check("mv /elsewhere/a b"), Some(FenceVerdict::PathAsk { message: READ_BLOCKED.into(), reason: READ_BLOCKED.into() }));
        assert_eq!(check("cp a /elsewhere/b"), None);
        assert_eq!(check("cat /elsewhere/notes.txt"), None);
        let denied = |_: &Path, _: &str| PathRead::Denied { code: "rule:policySettings" };
        assert_eq!(fence_check("cp secret.txt out.txt", cwd, false, false, &denied), Some(FenceVerdict::Deny { code: "rule:policySettings" }));
    }
}
