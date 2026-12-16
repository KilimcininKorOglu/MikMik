use std::collections::BTreeMap;

use unicode_width::UnicodeWidthStr;

use super::format::js_len;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Init,
    Run,
    Show,
    Label,
    Export,
    Find,
}

impl Command {
    pub(crate) fn mode(self) -> &'static str {
        match self {
            Command::Init => "init",
            Command::Run => "run",
            Command::Show => "show",
            Command::Label => "label",
            Command::Export => "export",
            Command::Find => "find",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Given {
    Flag,
    Text(String),
    List(Vec<String>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Opts(BTreeMap<String, Given>);

impl Opts {
    pub(crate) fn flag(&self, name: &str) -> bool {
        matches!(self.0.get(name), Some(Given::Flag))
    }

    pub(crate) fn text(&self, name: &str) -> Option<String> {
        match self.0.get(name)? {
            Given::Text(text) => Some(text.clone()),
            Given::List(items) => items.last().cloned(),
            Given::Flag => None,
        }
    }

    pub(crate) fn list(&self, name: &str) -> Option<Vec<String>> {
        match self.0.get(name)? {
            Given::List(items) => Some(items.clone()),
            Given::Text(text) => Some(vec![text.clone()]),
            Given::Flag => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Action {
    pub(crate) command: Command,
    pub(crate) args: Vec<String>,
    pub(crate) opts: Opts,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Parsed {
    Exit { code: i32, stdout: String, stderr: String },
    Action(Action),
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Widths {
    pub(crate) stdout: Option<usize>,
    pub(crate) stderr: Option<usize>,
}

impl Widths {
    #[cfg(unix)]
    pub(crate) fn current() -> Widths {
        Widths { stdout: columns(libc::STDOUT_FILENO), stderr: columns(libc::STDERR_FILENO) }
    }

    #[cfg(windows)]
    pub(crate) fn current() -> Widths {
        use std::io::IsTerminal;
        let width = || crossterm::terminal::size().ok().map(|(columns, _)| usize::from(columns));
        Widths {
            stdout: std::io::stdout().is_terminal().then(width).flatten(),
            stderr: std::io::stderr().is_terminal().then(width).flatten(),
        }
    }
}

#[cfg(unix)]
fn columns(fd: i32) -> Option<usize> {
    // SAFETY: `isatty` and `TIOCGWINSZ` only read the descriptor's state into
    // a zeroed `winsize` this frame owns.
    unsafe {
        if libc::isatty(fd) != 1 {
            return None;
        }
        let mut size: libc::winsize = std::mem::zeroed();
        (libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) == 0).then_some(size.ws_col as usize)
    }
}

#[derive(Clone, Debug)]
struct Opt {
    flags: &'static str,
    description: &'static str,
    short: Option<String>,
    long: Option<String>,
    required: bool,
    optional: bool,
    variadic: bool,
}

fn opt(flags: &'static str, description: &'static str) -> Opt {
    let chars: Vec<char> = flags.chars().collect();
    let (mut n, mut i, mut o) = (chars.len(), None::<usize>, chars.len());
    let (mut required, mut optional) = (false, false);
    for s in (0..chars.len()).rev() {
        match chars[s] {
            '<' => required = true,
            '[' => optional = true,
            ' ' | ',' | '|' => {
                if s + 1 < n {
                    i = Some(s + 1);
                    o = n;
                }
                n = s;
            }
            _ => {}
        }
    }
    let r: String = chars[..n].iter().collect();
    let (short, long) = match i {
        Some(i) if i > 0 && !matches!(chars[i], '<' | '[') => (Some(r), Some(chars[i..o].iter().collect())),
        _ if n == 2 && r.starts_with('-') && r != "--" => (Some(r), None),
        _ => (None, Some(r)),
    };
    let a = chars.len().saturating_sub(4);
    let tail: String = chars[a..].iter().collect();
    let variadic = chars.len() >= 5 && (tail == "...>" || tail == "...]") && (chars[a - 1].is_alphanumeric() || chars[a - 1] == '_');
    Opt { flags, description, short, long, required, optional, variadic }
}

impl Opt {
    fn attribute(&self) -> String {
        let name = self.long.as_deref().or(self.short.as_deref()).unwrap_or("");
        let name = name.trim_start_matches('-');
        let mut out = String::new();
        let mut upper = false;
        for ch in name.chars() {
            if ch == '-' {
                upper = true;
            } else if upper {
                out.extend(ch.to_uppercase());
                upper = false;
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn matches(&self, word: &str) -> bool {
        self.short.as_deref() == Some(word) || self.long.as_deref() == Some(word)
    }
}

#[derive(Clone, Debug)]
struct Arg {
    required: bool,
    variadic: bool,
    name: String,
    placeholder: String,
}

fn arg(spec: &str) -> Arg {
    let required = !spec.starts_with('[');
    let inner = if required && !spec.starts_with('<') { spec } else { &spec[1..spec.len() - 1] };
    let variadic = inner.len() > 3 && inner.ends_with("...");
    Arg {
        required,
        variadic,
        name: if variadic { inner[..inner.len() - 3].to_string() } else { inner.to_string() },
        placeholder: if required { format!("<{inner}>") } else { format!("[{inner}]") },
    }
}

#[derive(Clone, Debug)]
struct Cmd {
    name: String,
    description: &'static str,
    args: Vec<Arg>,
    options: Vec<Opt>,
    commands: Vec<Cmd>,
    hidden: bool,
    action: Option<Command>,
    excess: bool,
}

impl Cmd {
    fn new(spec: &str, description: &'static str) -> Cmd {
        let mut words = spec.split(' ');
        let name = words.next().unwrap_or("").to_string();
        Cmd {
            name,
            description,
            args: words.map(arg).collect(),
            options: Vec::new(),
            commands: Vec::new(),
            hidden: false,
            action: None,
            excess: false,
        }
    }

    fn option(mut self, flags: &'static str, description: &'static str) -> Cmd {
        self.options.push(opt(flags, description));
        self
    }

    fn eval_dir(self) -> Cmd {
        self.option(EVAL_DIR.0, EVAL_DIR.1)
    }

    fn action(mut self, command: Command) -> Cmd {
        self.action = Some(command);
        self
    }

    fn hidden(mut self) -> Cmd {
        self.hidden = true;
        self
    }

    fn sub(&self, name: Option<&str>) -> Option<&Cmd> {
        let name = name?;
        self.commands.iter().find(|c| c.name == name)
    }

    fn help_word(&self, word: Option<&str>) -> bool {
        word == Some("help") && !self.commands.is_empty() && self.action.is_none() && self.sub(Some("help")).is_none()
    }

    fn find_option(&self, word: &str) -> Option<&Opt> {
        self.options.iter().find(|o| o.matches(word))
    }
}

const EVAL_DIR: (&str, &str) = ("--eval-dir <dir>", "The folder that holds the eval set (default: .claude/code-review/eval)");

fn tree() -> Cmd {
    let init = Cmd::new("init", "Set up the eval folder: config.yaml, an empty cases.yaml, and a .gitignore")
        .eval_dir()
        .option(
            "--add-cases <file>",
            "Check the cases in a YAML file, or on stdin with -, and add them to cases.yaml. A case with the base and head of a saved one adds its new findings to it",
        )
        .action(Command::Init);
    let run = Cmd::new(
        "run",
        "Review every case, score the comments, and print the results. Each review is a paid model run. Exits 0 when every case is scored and saved, 1 on an unknown option or argument, else 2 (130 after Ctrl+C)",
    )
    .option("--model <model>", "The model for /code-review and the judge (default: your model in Claude Code)")
    .option("--sample <n>", "Review this many cases, 6 or more, half of them healthy PRs: the same ones while the set stays the same")
    .option("--continue", "If the last run stopped early, go on with it: review only the cases that it did not finish")
    .option(
        "--max-cost <dollars>",
        "This run's cost limit in dollars, in place of the one that show prints. The run won't start if its lowest estimate is above it. Past it, the run asks whether to go on, or stops where nobody can answer",
    )
    .eval_dir()
    .action(Command::Run);
    let show = Cmd::new("show [names...]", "Print the eval set's size and the last whole run, or one case of it: show <case>")
        .option("--compare", "Compare the last whole run with the one before, or two that you name: show --compare <run> <run>")
        .option("--history", "List the runs, and mark where settings, cases, or REVIEW.md changed")
        .option("--extras", "List the last whole run's important comments on healthy PRs that have no label yet")
        .option("--limit <n>", "With --extras: this many places at most (default: 10)")
        .option("--run <run>", "Print this run instead (a name from --history)")
        .eval_dir()
        .option("--json", "Write to stdout as JSON. Use it alone or with --run")
        .action(Command::Show);
    let label = Cmd::new(
        "label <answer> <ids...>",
        "Save your answer, real or not_worth_raising, on comments of one case that show --extras lists. No model runs",
    )
    .eval_dir()
    .action(Command::Label);
    let export = Cmd::new("export", "Zip config.yaml and cases.yaml, without results, as <repo>-evals.zip in the eval folder").eval_dir().action(Command::Export);
    let find = Cmd::new(
        "find",
        "List reverts and fixes in the git history, each with the earlier changes that it points back to. Leaves out fixes that a case names as its source",
    )
    .hidden()
    .option(
        "--resolve <ref...>",
        "Instead of the list, print the base and head to review for each pull request number, commit, or FIRST..LAST of a rebase merge, both ends included",
    )
    .option("--trace <ref...>", "Instead of the list, print the earlier changes that each of these fixes points back to")
    .option(
        "--controls-for <ref>",
        "Instead of the list, print changes of about the same size and date as this one that no later revert or fix names. Those whose lines nobody changed since come first",
    )
    .option("--limit <n>", "Print this many at most. For the list and --controls-for only")
    .option(
        "--path <path...>",
        "Print only changes to these folders or files: exact paths from the repository's top folder. For the list and --controls-for only",
    )
    .eval_dir()
    .action(Command::Find);
    let mut eval = Cmd::new(
        "eval",
        "Test code review on this repo's past bugs: run a reviewer on each case of an eval set and score its comments. /eval-builder builds the set with you",
    );
    eval.commands = vec![init, run, show, label, export, find];
    let mut review = Cmd::new("code-review", "Test code review on a repo").hidden();
    review.excess = true;
    review.commands = vec![eval];
    review
}

fn help_flag() -> Opt {
    opt("-h, --help", "Display help for command")
}

fn usage_error(message: String) -> Parsed {
    Parsed::Exit { code: 1, stdout: String::new(), stderr: format!("error: {message}\n") }
}

fn option_like(word: &str) -> bool {
    word.len() > 1 && word.starts_with('-')
}

fn value_at(args: &[String], at: usize) -> bool {
    args.get(at).is_some_and(|word| !option_like(word))
}

fn store(values: &mut BTreeMap<String, Given>, option: &Opt, given: &[String]) {
    let key = option.attribute();
    if option.variadic && !given.is_empty() {
        let mut list = match values.get(&key) {
            Some(Given::List(items)) => items.clone(),
            _ => Vec::new(),
        };
        list.extend(given.iter().cloned());
        values.insert(key, Given::List(list));
        return;
    }
    match given.last() {
        Some(value) => values.insert(key, Given::Text(value.clone())),
        None if option.optional || !option.required => values.insert(key, Given::Flag),
        None => values.insert(key, Given::Text(String::new())),
    };
}

struct Split {
    operands: Vec<String>,
    unknown: Vec<String>,
    values: BTreeMap<String, Given>,
}

fn parse_options(cmd: &Cmd, args: &[String]) -> Result<Split, Parsed> {
    let (mut operands, mut unknown) = (Vec::new(), Vec::new());
    let mut values = BTreeMap::new();
    let mut into_unknown = false;
    let mut at = 0;
    let mut pending: Option<String> = None;
    while pending.is_some() || at < args.len() {
        let word = match pending.take() {
            Some(word) => word,
            None => {
                at += 1;
                args[at - 1].clone()
            }
        };
        if word == "--" {
            if into_unknown {
                unknown.push(word);
            }
            break;
        }
        if option_like(&word) {
            if let Some(option) = cmd.find_option(&word) {
                let from = at;
                if option.required {
                    if at == args.len() {
                        return Err(usage_error(format!("option '{}' argument missing", option.flags)));
                    }
                    at += 1;
                } else if option.optional && value_at(args, at) {
                    at += 1;
                }
                while option.variadic && value_at(args, at) {
                    at += 1;
                }
                store(&mut values, option, &args[from..at]);
                continue;
            }
            let long = word.as_bytes()[1] == b'-';
            let split = if long { word.find('=') } else { Some(2) };
            let named = split.filter(|i| *i > 0).and_then(|i| word.get(..i)).and_then(|name| cmd.find_option(name));
            if let (Some(option), Some(i)) = (named, split) {
                if option.required || option.optional {
                    let value = word[if long { i + 1 } else { i }..].to_string();
                    store(&mut values, option, &[value]);
                    continue;
                }
                if !long {
                    store(&mut values, option, &[]);
                    pending = Some(format!("-{}", &word[i..]));
                    continue;
                }
            }
            into_unknown = true;
        }
        if operands.len() + unknown.len() == 0 {
            let sub = cmd.sub(Some(&word)).is_some();
            if sub || cmd.help_word(Some(&word)) {
                operands.push(word);
                into_unknown = sub;
                break;
            }
        }
        if into_unknown {
            unknown.push(word);
        } else {
            operands.push(word);
        }
    }
    let rest = args[at..].iter().cloned();
    if into_unknown {
        unknown.extend(rest);
    } else {
        operands.extend(rest);
    }
    Ok(Split { operands, unknown, values })
}

fn did_you_mean(word: &str, candidates: &[String]) -> String {
    let prefix = if word.starts_with("--") { "--" } else { "" };
    let stripped: Vec<String> = candidates.iter().map(|c| c.get(prefix.len()..).unwrap_or("").to_string()).collect();
    let mut close = crate::suggest_similar(&word[prefix.len()..], &stripped);
    if close.is_empty() {
        return String::new();
    }
    close.sort_by(|a, b| crate::agent_import::locale_compare(a, b));
    let listed = close.iter().map(|c| format!("{prefix}{c}")).collect::<Vec<_>>().join(", ");
    format!("\n(Did you mean {}{listed}?)", if close.len() > 1 { "one of " } else { "" })
}

pub(crate) fn parse(args: &[String], widths: &Widths) -> Parsed {
    let root = tree();
    let mut lineage: Vec<&Cmd> = vec![&root];
    let mut leading: Vec<String> = Vec::new();
    let mut words: Vec<String> = args.to_vec();
    loop {
        let cmd = *lineage.last().expect("a command");
        let split = match parse_options(cmd, &words) {
            Ok(split) => split,
            Err(exit) => return exit,
        };
        let operands: Vec<String> = leading.iter().cloned().chain(split.operands).collect();
        let all = operands.len() + split.unknown.len();
        if let Some(sub) = cmd.sub(operands.first().map(String::as_str)) {
            lineage.push(sub);
            leading = operands[1..].to_vec();
            words = split.unknown;
            continue;
        }
        if cmd.help_word(operands.first().map(String::as_str)) {
            let named = operands.get(1).map(String::as_str);
            return match cmd.sub(named) {
                Some(sub) => {
                    let mut path = lineage.clone();
                    path.push(sub);
                    help(&path, false, widths)
                }
                None => help(&lineage, named.is_some(), widths),
            };
        }
        let group = cmd.action.is_none() && !cmd.commands.is_empty();
        if group && all == 0 {
            return help(&lineage, true, widths);
        }
        if split.unknown.iter().any(|word| word == "-h" || word == "--help") {
            return help(&lineage, false, widths);
        }
        if group && !operands.is_empty() {
            let names: Vec<String> = visible_commands(cmd).iter().map(|c| c.name.clone()).collect();
            return usage_error(format!("unknown command '{}'{}", operands[0], did_you_mean(&operands[0], &names)));
        }
        if let Some(first) = split.unknown.first() {
            let suggestion = if first.starts_with("--") {
                let longs: Vec<String> = visible_options(cmd).iter().filter_map(|o| o.long.clone()).collect();
                did_you_mean(first, &longs)
            } else {
                String::new()
            };
            return usage_error(format!("unknown option '{first}'{suggestion}"));
        }
        if group {
            return help(&lineage, true, widths);
        }
        if let Some(missing) = cmd.args.iter().skip(operands.len()).find(|a| a.required) {
            return usage_error(format!("missing required argument '{}'", missing.name));
        }
        let expected = cmd.args.len();
        if operands.len() > expected && !cmd.excess && !cmd.args.last().is_some_and(|a| a.variadic) {
            return usage_error(format!(
                "too many arguments for '{}'. Expected {expected} {} but got {}.",
                cmd.name,
                if expected == 1 { "argument" } else { "arguments" },
                operands.len()
            ));
        }
        let Some(command) = cmd.action else {
            return help(&lineage, true, widths);
        };
        return Parsed::Action(Action { command, args: operands, opts: Opts(split.values) });
    }
}

fn help(lineage: &[&Cmd], error: bool, widths: &Widths) -> Parsed {
    let width = if error { widths.stderr } else { widths.stdout };
    let text = format_help(lineage, width.filter(|w| *w > 0).unwrap_or(80));
    if error {
        Parsed::Exit { code: 1, stdout: String::new(), stderr: text }
    } else {
        Parsed::Exit { code: 0, stdout: text, stderr: String::new() }
    }
}

fn option_key(option: &Opt) -> String {
    match (&option.long, &option.short) {
        (Some(long), _) => long.trim_start_matches("--").to_string(),
        (None, Some(short)) => short.trim_start_matches('-').to_string(),
        (None, None) => String::new(),
    }
}

fn visible_options(cmd: &Cmd) -> Vec<Opt> {
    let mut options: Vec<Opt> = cmd.options.clone();
    options.push(help_flag());
    options.sort_by(|a, b| crate::agent_import::locale_compare(&option_key(a), &option_key(b)));
    options
}

fn visible_commands(cmd: &Cmd) -> Vec<Cmd> {
    let mut commands: Vec<Cmd> = cmd.commands.iter().filter(|c| !c.hidden).cloned().collect();
    if cmd.help_word(Some("help")) {
        commands.push(Cmd::new("help [command]", "display help for command"));
    }
    commands.sort_by(|a, b| crate::agent_import::locale_compare(&a.name, &b.name));
    commands
}

fn subcommand_term(cmd: &Cmd) -> String {
    let mut parts = vec![cmd.name.clone()];
    if !cmd.options.is_empty() {
        parts.push("[options]".into());
    }
    parts.extend(cmd.args.iter().map(|a| a.placeholder.clone()));
    parts.join(" ")
}

fn command_usage(lineage: &[&Cmd]) -> String {
    let cmd = lineage.last().expect("a command");
    let mut usage = vec!["[options]".to_string()];
    if !cmd.commands.is_empty() {
        usage.push("[command]".into());
    }
    usage.extend(cmd.args.iter().map(|a| a.placeholder.clone()));
    let mut words = vec!["claude".to_string()];
    words.extend(lineage.iter().map(|c| c.name.clone()));
    words.push(usage.join(" "));
    words.join(" ")
}

fn width_of(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn wrap(text: &str, width: usize) -> String {
    static TOKEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\s*\S+").expect("token"));
    static INDENTED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^\s+\S").expect("indented"));
    let width = width.max(1);
    let mut out: Vec<String> = Vec::new();
    for line in text.split('\n') {
        if INDENTED.is_match(line) {
            out.push(line.to_string());
            continue;
        }
        let mut tokens = TOKEN.find_iter(line).map(|m| m.as_str()).peekable();
        if tokens.peek().is_none() {
            out.push(String::new());
            continue;
        }
        let (mut current, mut used, mut started) = (String::new(), 0usize, false);
        for token in tokens {
            let w = width_of(token);
            if !started {
                current = token.to_string();
                used = w;
                started = true;
            } else if used + w <= width {
                current.push_str(token);
                used += w;
            } else {
                out.push(std::mem::take(&mut current));
                let bare = token.trim_start();
                current = bare.to_string();
                used = width_of(bare);
            }
        }
        out.push(current);
    }
    out.join("\n")
}

fn row(term: &str, description: &str, pad: usize, width: usize) -> String {
    const INDENT: usize = 2;
    const GAP: usize = 2;
    const MIN: usize = 30;
    const HANG: usize = 4;
    let lead = " ".repeat(INDENT);
    if description.is_empty() {
        return format!("{lead}{term}");
    }
    let used = width_of(term);
    if description.contains('\n') {
        let gap = if used <= pad { " ".repeat(pad - used + GAP) } else { " ".repeat(GAP) };
        return format!("{lead}{term}{gap}{description}").replace('\n', &format!("\n{lead}"));
    }
    let room = width as i64 - INDENT as i64 - pad as i64 - GAP as i64;
    if used <= pad && room >= MIN as i64 {
        let gap = " ".repeat(pad - used + GAP);
        let hang = " ".repeat(INDENT + pad + GAP);
        return format!("{lead}{term}{gap}{}", wrap(description, room as usize).replace('\n', &format!("\n{hang}")));
    }
    let hang = " ".repeat(INDENT + HANG);
    let text = wrap(description, width.saturating_sub(INDENT + HANG));
    format!("{lead}{term}\n{hang}{}", text.replace('\n', &format!("\n{hang}")))
}

fn format_help(lineage: &[&Cmd], width: usize) -> String {
    let cmd = lineage.last().expect("a command");
    let options = visible_options(cmd);
    let commands = visible_commands(cmd);
    let terms_width = options
        .iter()
        .map(|o| js_len(o.flags))
        .chain(commands.iter().map(|c| js_len(&subcommand_term(c))))
        .max()
        .unwrap_or(0);
    let pad = terms_width.min(36);
    let mut lines = vec![format!("Usage: {}", command_usage(lineage)), String::new()];
    if !cmd.description.is_empty() {
        lines.push(wrap(cmd.description, width));
        lines.push(String::new());
    }
    let mut section = |title: &str, rows: Vec<String>| {
        if !rows.is_empty() {
            lines.push(title.to_string());
            lines.extend(rows);
            lines.push(String::new());
        }
    };
    section("Options:", options.iter().map(|o| row(o.flags, o.description, pad, width)).collect());
    section(
        "Commands:",
        commands.iter().map(|c| row(&subcommand_term(c), c.description, pad, width)).collect(),
    );
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_words(text: &str) -> Parsed {
        let words: Vec<String> = text.split(' ').filter(|w| !w.is_empty()).map(str::to_string).collect();
        parse(&words, &Widths::default())
    }

    fn action(text: &str) -> Action {
        match parse_words(text) {
            Parsed::Action(action) => action,
            other => panic!("{text}: {other:?}"),
        }
    }

    fn stderr(text: &str) -> (i32, String) {
        match parse_words(text) {
            Parsed::Exit { code, stderr, .. } => (code, stderr),
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn eval_model_selects_both_parties_and_explains_api_prices() {
        let run = action("eval run --model=claude-fable-5-2");
        let model = super::super::eval_model(run.opts.text("model").as_deref());
        assert_eq!(model, "claude-fable-5-2");
        let note = super::super::price_note(&model);
        assert!(note.contains("billed to usage credits where your plan leaves it out"));
        assert!(note.ends_with("at API prices."));
        assert_eq!(stderr("eval run --model").0, 1);
    }

    #[test]
    fn options_and_arguments_reach_the_handlers() {
        let run = action("eval run --sample 8 --continue --max-cost=12.5 --eval-dir evals");
        assert_eq!(run.command, Command::Run);
        assert_eq!(run.opts.text("sample").as_deref(), Some("8"));
        assert!(run.opts.flag("continue"));
        assert_eq!(run.opts.text("maxCost").as_deref(), Some("12.5"));
        assert_eq!(run.opts.text("evalDir").as_deref(), Some("evals"));
        let label = action("eval label real a1 b2");
        assert_eq!(label.args, ["real", "a1", "b2"]);
        let find = action("eval find --path a b --path c --controls-for x");
        assert_eq!(find.opts.list("path"), Some(vec!["a".to_string(), "b".into(), "c".into()]));
        assert_eq!(find.opts.text("controlsFor").as_deref(), Some("x"));
        assert_eq!(action("eval show -- --json").args, ["--json"]);
    }

    #[test]
    fn usage_errors_read_as_commander_prints_them() {
        assert_eq!(stderr("eval run --sampel 3"), (1, "error: unknown option '--sampel'\n(Did you mean --sample?)\n".into()));
        assert_eq!(stderr("eval run --sample"), (1, "error: option '--sample <n>' argument missing\n".into()));
        assert_eq!(stderr("eval init extra"), (1, "error: too many arguments for 'init'. Expected 0 arguments but got 1.\n".into()));
        assert_eq!(stderr("eval label real"), (1, "error: missing required argument 'ids'\n".into()));
        assert_eq!(stderr("eval sho"), (1, "error: unknown command 'sho'\n(Did you mean show?)\n".into()));
        assert_eq!(stderr("eval --continue=x run").1, "error: unknown option '--continue=x'\n");
    }

    #[test]
    fn help_goes_to_stdout_when_asked_and_to_stderr_when_a_command_is_missing() {
        let Parsed::Exit { code: 1, stderr, .. } = parse_words("eval") else { panic!("bare eval") };
        assert!(stderr.starts_with("Usage: claude code-review eval [options] [command]\n\nTest code review on this repo's past bugs: run a reviewer on each case of an\neval set and score its comments. /eval-builder builds the set with you\n\nOptions:\n  -h, --help"));
        assert!(stderr.contains("\nCommands:\n  export [options]"));
        assert!(!stderr.contains("find"));
        let Parsed::Exit { code: 0, stdout, .. } = parse_words("eval help run") else { panic!("help run") };
        assert!(stdout.starts_with("Usage: claude code-review eval run [options]\n"));
        let Parsed::Exit { code: 0, stdout, .. } = parse_words("eval show --bogus -h") else { panic!("-h") };
        assert!(stdout.starts_with("Usage: claude code-review eval show [options] [names...]\n"));
    }

    #[test]
    fn rows_wrap_beside_their_term_or_below_it() {
        assert_eq!(row("--a", "one two three", 4, 80), "  --a   one two three");
        assert_eq!(row("--a", "one two three", 4, 37), "  --a\n      one two three");
        assert_eq!(wrap("aaa bbb ccc", 7), "aaa bbb\nccc");
    }
}
