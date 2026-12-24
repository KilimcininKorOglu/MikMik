use std::collections::{HashSet, VecDeque};

const SEARCH: &[&str] = &[
    "find", "grep", "rg", "ag", "ack", "locate", "which", "whereis",
];
const READ: &[&str] = &[
    "cat", "head", "tail", "less", "more", "wc", "stat", "file", "strings", "jq", "awk", "cut",
    "sort", "uniq", "tr",
];
const LIST: &[&str] = &["ls", "tree", "du"];
const NOOP: &[&str] = &["echo", "printf", "true", "false", ":"];

fn allowed(word: &str) -> bool {
    SEARCH.contains(&word) || READ.contains(&word) || LIST.contains(&word) || NOOP.contains(&word)
}

pub enum FoldCall {
    Path(String),
    ReadOp,
    Search,
    List,
    Shell,
    Mcp(String),
    Script,
    Absorbed,
}

#[derive(Default)]
pub struct FoldAcc {
    paths: HashSet<String>,
    read_ops: usize,
    search: usize,
    list: usize,
    read_peak: usize,
    shell: usize,
    mcp: usize,
    mcp_labels: Vec<String>,
    working: bool,
}

impl FoldAcc {
    pub fn push(&mut self, call: FoldCall) {
        match call {
            FoldCall::Path(path) => {
                self.paths.insert(path);
            }
            FoldCall::ReadOp => self.read_ops += 1,
            FoldCall::Search => self.search += 1,
            FoldCall::List => self.list += 1,
            FoldCall::Shell => self.shell += 1,
            FoldCall::Mcp(label) => {
                self.mcp += 1;
                if !self.mcp_labels.contains(&label) {
                    self.mcp_labels.push(label);
                }
            }
            FoldCall::Script | FoldCall::Absorbed => {}
        }
        let read = if self.paths.is_empty() {
            self.read_ops
        } else {
            self.paths.len()
        };
        self.read_peak = self.read_peak.max(read);
    }

    pub fn read(&self) -> usize {
        self.read_peak
    }

    pub fn search(&self) -> usize {
        self.search
    }

    pub fn list(&self) -> usize {
        self.list
    }

    pub fn shell(&self) -> usize {
        self.shell
    }

    pub fn mcp(&self) -> usize {
        self.mcp
    }

    pub fn mcp_label(&self) -> String {
        let label = self
            .mcp_labels
            .iter()
            .map(|label| label.strip_prefix("claude.ai ").unwrap_or(label))
            .collect::<Vec<_>>()
            .join(", ");
        if label.is_empty() { "MCP".to_string() } else { label }
    }

    pub fn work(&mut self) {
        self.working = true;
    }

    pub fn working(&self) -> bool {
        self.working
    }

    pub fn counts_nothing(&self) -> bool {
        self.read() == 0 && self.search == 0 && self.list == 0 && self.shell == 0 && self.mcp == 0
    }
}

const HINT_MAX: usize = 300;

pub fn sanitize(text: &str) -> String {
    let stripped: String = text
        .chars()
        .filter(|c| {
            let n = *c as u32;
            !(n <= 8 || (14..=31).contains(&n) || (127..=159).contains(&n))
        })
        .collect();
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn truncate_hint(text: &str) -> String {
    if text.chars().count() > HINT_MAX {
        let mut out: String = text.chars().take(HINT_MAX - 1).collect();
        out.push('…');
        out
    } else {
        text.to_string()
    }
}

pub fn use_hint(text: &str) -> String {
    truncate_hint(&sanitize(text))
}

pub fn command_hint(command: &str) -> String {
    let lines: Vec<String> = command
        .split('\n')
        .map(sanitize)
        .filter(|line| !line.is_empty())
        .collect();
    truncate_hint(&format!("$ {}", lines.join("\n")))
}

fn first_token(command: &str) -> Option<&str> {
    let mut rest = command;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix('#') {
            match after.find('\n') {
                Some(i) => {
                    rest = &after[i + 1..];
                    continue;
                }
                None => return None,
            }
        }
        if let Some(after) = rest.strip_prefix("\\\n") {
            rest = after;
            continue;
        }
        break;
    }
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '|' | '&' | ';' | '<' | '>' | '(' | ')'))
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(&rest[..end])
    }
}

pub fn bash_call(command: &str) -> Option<FoldCall> {
    let first = first_token(command)?;
    if !allowed(first) {
        return None;
    }
    let mut search = false;
    let mut list = false;
    let mut any = false;
    for segment in simple_commands(command) {
        let word = segment.split_whitespace().next().unwrap_or("");
        if word.is_empty() || NOOP.contains(&word) {
            continue;
        }
        if !allowed(word) {
            return None;
        }
        any = true;
        search |= SEARCH.contains(&word);
        list |= LIST.contains(&word);
    }
    if !any {
        return None;
    }
    Some(if list {
        FoldCall::List
    } else if search {
        FoldCall::Search
    } else {
        FoldCall::ReadOp
    })
}

fn flush(buf: &mut String, out: &mut Vec<String>) {
    let trimmed = buf.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
    buf.clear();
}

pub fn simple_commands(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut heredocs: VecDeque<(String, bool)> = VecDeque::new();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' => {
                let start = i;
                i += 1;
                while i < chars.len() {
                    let d = chars[i];
                    i += 1;
                    if d == '\'' {
                        break;
                    }
                }
                buf.extend(&chars[start..i]);
            }
            '"' | '`' => {
                let quote = c;
                let start = i;
                i += 1;
                while i < chars.len() {
                    let d = chars[i];
                    i += 1;
                    if d == '\\' {
                        if i < chars.len() {
                            i += 1;
                        }
                    } else if d == quote {
                        break;
                    }
                }
                buf.extend(&chars[start..i]);
            }
            '\\' => {
                if chars.get(i + 1) == Some(&'\n') {
                    i += 2;
                } else {
                    let start = i;
                    i += 1;
                    if i < chars.len() {
                        i += 1;
                    }
                    buf.extend(&chars[start..i]);
                }
            }
            '#' if buf.is_empty() || buf.ends_with(char::is_whitespace) => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '\n' => {
                flush(&mut buf, &mut out);
                i += 1;
                while let Some((delim, strip_tabs)) = heredocs.pop_front() {
                    i = skip_heredoc_body(&chars, i, &delim, strip_tabs);
                }
            }
            ';' => {
                flush(&mut buf, &mut out);
                i += 1;
            }
            '&' => {
                if chars.get(i + 1) == Some(&'&') {
                    flush(&mut buf, &mut out);
                    i += 2;
                } else if chars.get(i + 1) == Some(&'>') {
                    trim_fd(&mut buf);
                    i = redirect(&chars, i, &mut heredocs);
                } else {
                    flush(&mut buf, &mut out);
                    i += 1;
                }
            }
            '|' => {
                flush(&mut buf, &mut out);
                i += if matches!(chars.get(i + 1), Some('|') | Some('&')) {
                    2
                } else {
                    1
                };
            }
            '<' | '>' => {
                trim_fd(&mut buf);
                i = redirect(&chars, i, &mut heredocs);
            }
            _ => {
                buf.push(c);
                i += 1;
            }
        }
    }
    flush(&mut buf, &mut out);
    out
}

fn trim_fd(buf: &mut String) {
    let keep = buf.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    if keep < buf.len() && buf[..keep].chars().next_back().map_or(true, char::is_whitespace) {
        buf.truncate(keep);
    }
}

fn redirect(chars: &[char], i: usize, heredocs: &mut VecDeque<(String, bool)>) -> usize {
    let at = |k: usize| chars.get(k).copied();
    let starts = |pattern: &str| {
        pattern
            .chars()
            .enumerate()
            .all(|(offset, c)| at(i + offset) == Some(c))
    };
    let (op, heredoc, strip_tabs) = if starts("&>>") {
        ("&>>", false, false)
    } else if starts("&>") {
        ("&>", false, false)
    } else if starts(">>&") {
        (">>&", false, false)
    } else if starts("<<<") {
        ("<<<", false, false)
    } else if starts("<<-") {
        ("<<-", true, true)
    } else if starts("<<") {
        ("<<", true, false)
    } else if starts(">>") {
        (">>", false, false)
    } else if starts(">|") {
        (">|", false, false)
    } else if starts(">&") {
        (">&", false, false)
    } else if starts("<&") {
        ("<&", false, false)
    } else if starts("<>") {
        ("<>", false, false)
    } else if starts(">") {
        (">", false, false)
    } else {
        ("<", false, false)
    };
    let mut j = i + op.chars().count();
    if heredoc {
        let (delimiter, end) = read_delimiter(chars, j);
        if !delimiter.is_empty() {
            heredocs.push_back((delimiter, strip_tabs));
        }
        return end;
    }
    if op == ">&" || op == "<&" {
        while matches!(at(j), Some(' ') | Some('\t')) {
            j += 1;
        }
        if at(j) == Some('&') {
            j += 1;
            while at(j).is_some_and(|c| c.is_ascii_digit()) {
                j += 1;
            }
            return j;
        }
        if at(j).is_some_and(|c| c.is_ascii_digit() || c == '-') {
            j += 1;
            while at(j).is_some_and(|c| c.is_ascii_digit()) {
                j += 1;
            }
            return j;
        }
    }
    consume_word(chars, j)
}

fn read_delimiter(chars: &[char], mut j: usize) -> (String, usize) {
    while matches!(chars.get(j), Some(' ') | Some('\t')) {
        j += 1;
    }
    let mut delimiter = String::new();
    let mut quote: Option<char> = None;
    while j < chars.len() {
        let c = chars[j];
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                    j += 1;
                } else if c == '\\' && q == '"' {
                    j += 1;
                    if j < chars.len() {
                        delimiter.push(chars[j]);
                        j += 1;
                    }
                } else {
                    delimiter.push(c);
                    j += 1;
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                    j += 1;
                } else if c == '\\' {
                    j += 1;
                    if j < chars.len() {
                        delimiter.push(chars[j]);
                        j += 1;
                    }
                } else if c.is_whitespace()
                    || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')')
                {
                    break;
                } else {
                    delimiter.push(c);
                    j += 1;
                }
            }
        }
    }
    (delimiter, j)
}

fn consume_word(chars: &[char], mut j: usize) -> usize {
    while matches!(chars.get(j), Some(' ') | Some('\t')) {
        j += 1;
    }
    let mut depth = 0usize;
    while j < chars.len() {
        let c = chars[j];
        if c == '\'' {
            j += 1;
            while j < chars.len() {
                let d = chars[j];
                j += 1;
                if d == '\'' {
                    break;
                }
            }
            continue;
        }
        if c == '"' || c == '`' {
            let quote = c;
            j += 1;
            while j < chars.len() {
                let d = chars[j];
                j += 1;
                if d == '\\' {
                    if j < chars.len() {
                        j += 1;
                    }
                } else if d == quote {
                    break;
                }
            }
            continue;
        }
        if c == '\\' {
            j += 2;
            continue;
        }
        if c == '$' && chars.get(j + 1) == Some(&'(') {
            depth += 1;
            j += 2;
            continue;
        }
        if c == '(' {
            depth += 1;
            j += 1;
            continue;
        }
        if c == ')' && depth > 0 {
            depth -= 1;
            j += 1;
            continue;
        }
        if depth == 0 && (c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | ')')) {
            break;
        }
        j += 1;
    }
    j
}

fn skip_heredoc_body(chars: &[char], mut i: usize, delimiter: &str, strip_tabs: bool) -> usize {
    while i < chars.len() {
        let mut j = i;
        while j < chars.len() && chars[j] != '\n' {
            j += 1;
        }
        let line: String = chars[i..j].iter().collect();
        let line = line.strip_suffix('\r').unwrap_or(&line);
        let line = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line
        };
        let done = line == delimiter;
        i = if j < chars.len() { j + 1 } else { j };
        if done {
            break;
        }
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(command: &str) -> Option<&'static str> {
        match bash_call(command)? {
            FoldCall::List => Some("list"),
            FoldCall::Search => Some("search"),
            FoldCall::ReadOp => Some("read"),
            FoldCall::Path(_) => Some("path"),
            FoldCall::Shell => Some("shell"),
            FoldCall::Mcp(_) => Some("mcp"),
            FoldCall::Script => Some("script"),
            FoldCall::Absorbed => Some("absorbed"),
        }
    }

    #[test]
    fn single_commands() {
        assert_eq!(call("ls -la"), Some("list"));
        assert_eq!(call("cat a b"), Some("read"));
        assert_eq!(call("grep -n hello a.txt"), Some("search"));
        assert_eq!(call("du -sh ."), Some("list"));
        assert_eq!(call("find . -name '*.txt'"), Some("search"));
        assert_eq!(call("printf s"), None);
        assert_eq!(call("npm install"), None);
        assert_eq!(call("FOO=1 cat"), None);
        assert_eq!(call("/bin/cat a"), None);
    }

    #[test]
    fn separators_and_pipes() {
        assert_eq!(call("ls; grep -n x a"), Some("list"));
        assert_eq!(call("cat a; grep -n x a"), Some("search"));
        assert_eq!(call("grep -n x a | wc -l"), Some("search"));
        assert_eq!(call("ls | wc -l"), Some("list"));
        assert_eq!(call("cat a && cat b"), Some("read"));
        assert_eq!(call("echo hi; cat a"), Some("read"));
        assert_eq!(call("ls\ngrep -n x a"), Some("list"));
        assert_eq!(call("true; ls"), Some("list"));
        assert_eq!(call("cat a; printf x"), Some("read"));
        assert_eq!(call("&& ls"), None);
    }

    #[test]
    fn quotes_and_comments() {
        assert_eq!(call("echo ';'"), None);
        assert_eq!(call("echo \"a;b\""), None);
        assert_eq!(call("# c\nls"), Some("list"));
        assert_eq!(call("cat a # trailing"), Some("read"));
        assert_eq!(call("echo '#'; ls"), Some("list"));
    }

    #[test]
    fn redirections() {
        assert_eq!(call("cat a 2>&1"), Some("read"));
        assert_eq!(call("cat a > out"), Some("read"));
        assert_eq!(call("> out cat a"), None);
        assert_eq!(call("ls 2>/dev/null"), Some("list"));
        assert_eq!(call("cat a &> out"), Some("read"));
        assert_eq!(call("ls file2>/dev/null"), Some("list"));
    }

    #[test]
    fn substitutions_and_subshells() {
        assert_eq!(call("cat $(ls)"), Some("read"));
        assert_eq!(call("cat $(grep -n x a)"), Some("read"));
        assert_eq!(call("(cat a)"), None);
        assert_eq!(call("cat a; (ls)"), None);
        assert_eq!(call("{ cat a; }"), None);
    }

    #[test]
    fn heredocs() {
        assert_eq!(call("cat <<EOF\nrm -rf /\nEOF"), Some("read"));
        assert_eq!(call("cat <<'EOF'\nls\nEOF"), Some("read"));
        assert_eq!(call("cat <<-EOF\n\tls\n\tEOF"), Some("read"));
        assert_eq!(call("cat <<EOF; ls\nbody\nEOF"), Some("list"));
        assert_eq!(call("cat <<< 'x;y'"), Some("read"));
    }

    #[test]
    fn read_peak_follows_every_prefix() {
        let mut acc = FoldAcc::default();
        for call in [
            FoldCall::ReadOp,
            FoldCall::ReadOp,
            FoldCall::Path("c".into()),
        ] {
            acc.push(call);
        }
        assert_eq!(acc.read(), 2);
    }

    #[test]
    fn mcp_calls_count_and_name_each_server_once() {
        let mut acc = FoldAcc::default();
        assert_eq!(acc.mcp_label(), "MCP");
        for server in ["rowsrv", "claude.ai Slack", "rowsrv"] {
            acc.push(FoldCall::Mcp(server.into()));
        }
        assert_eq!(acc.mcp(), 3);
        assert_eq!(acc.mcp_label(), "rowsrv, Slack");
    }

    #[test]
    fn hints_are_flattened_and_capped() {
        assert_eq!(sanitize("  a\n\t b  "), "a b");
        assert_eq!(command_hint("ls\n\ngrep x"), "$ ls\ngrep x");
        let long = "x".repeat(400);
        assert_eq!(truncate_hint(&long).chars().count(), 300);
    }
}
