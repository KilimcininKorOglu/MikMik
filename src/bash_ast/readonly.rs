use super::analyze::{self, has_placeholder as ji, Cmd, Outcome};
use super::jsre::{lre, re, Re};
use super::readonly_table::TABLE;
use super::parser;

pub const MAX_COMMAND: usize = 10_000;

fn be(s: &str, sep: &str) -> String {
    match s.find(sep) {
        Some(i) => s[..i].to_string(),
        None => s.to_string(),
    }
}

fn is_command_node(t: &str) -> bool {
    t == "command" || t == "declaration_command"
}

fn command_node(e: &super::N, parent: Option<&super::N>) -> Option<super::N> {
    if is_command_node(&e.ty) {
        return Some(e.clone());
    }
    if e.ty == "variable_assignment" {
        if let Some(p) = parent {
            return p.children.iter().find(|c| is_command_node(&c.ty) && c.start > e.start).cloned();
        }
        return None;
    }
    if e.ty == "pipeline" {
        for c in &e.children {
            if let Some(found) = command_node(c, Some(e)) {
                return Some(found);
            }
        }
        return None;
    }
    if e.ty == "redirected_statement" {
        return e.children.iter().find(|c| is_command_node(&c.ty)).cloned();
    }
    for c in &e.children {
        if let Some(found) = command_node(c, Some(e)) {
            return Some(found);
        }
    }
    None
}

fn unquote_node(n: &super::Node) -> String {
    if n.ty == "word" {
        let mut out = String::new();
        let mut it = n.text.chars();
        while let Some(c) = it.next() {
            if c == '\\' {
                if let Some(next) = it.next() {
                    out.push(next);
                    continue;
                }
            }
            out.push(c);
        }
        out
    } else {
        strip_quotes(&n.text)
    }
}

fn strip_quotes(t: &str) -> String {
    let b = t.as_bytes();
    if b.len() >= 2 && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\'')) {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

const SUBSTITUTIONS: [&str; 2] = ["command_substitution", "process_substitution"];

fn command_words(e: &super::Node) -> Vec<String> {
    if e.ty == "declaration_command" {
        return match e.children.first() {
            Some(r) if ["export", "declare", "typeset", "readonly", "local", "unset", "unsetenv"].contains(&r.text.as_str()) => {
                vec![r.text.clone()]
            }
            _ => vec![],
        };
    }
    let mut out = Vec::new();
    let mut seen_name = false;
    for r in &e.children {
        if r.ty == "variable_assignment" {
            continue;
        }
        if r.ty == "command_name" || (!seen_name && r.ty == "word") {
            seen_name = true;
            let first = r.children.first().unwrap_or(r);
            if first.ty == "concatenation" {
                if first.children.iter().any(|s| SUBSTITUTIONS.contains(&s.ty.as_str())) {
                    out.push(first.text.clone());
                } else {
                    out.push(first.children.iter().map(|c| unquote_node(c)).collect::<String>());
                }
            } else {
                out.push(unquote_node(first));
            }
            continue;
        }
        if ["word", "string", "raw_string", "number"].contains(&r.ty.as_str()) {
            out.push(unquote_node(r));
        } else if r.ty == "concatenation" {
            if r.children.iter().any(|c| SUBSTITUTIONS.contains(&c.ty.as_str())) {
                break;
            }
            out.push(r.children.iter().map(|c| unquote_node(c)).collect::<String>());
        } else if SUBSTITUTIONS.contains(&r.ty.as_str()) {
            break;
        }
    }
    out
}

pub fn xd(text: &str) -> Vec<String> {
    if text.is_empty() || text.len() > MAX_COMMAND {
        return vec![];
    }
    let Some(root) = parser::parse(text).root else { return vec![] };
    match command_node(&root, None) {
        Some(c) => command_words(&c),
        None => vec![],
    }
}

pub fn le(text: &str) -> Vec<String> {
    if text.is_empty() {
        return vec![];
    }
    if text.len() > MAX_COMMAND {
        return vec![text.to_string()];
    }
    let Some(root) = parser::parse(text).root else { return vec![text.to_string()] };
    fn walk(n: &super::N, out: &mut Vec<String>) {
        if ["&&", "||", "|", ";", "&", "|&", "\n"].contains(&n.ty.as_str()) || n.ty == "comment" {
            return;
        }
        if n.ty == "redirected_statement" {
            for c in &n.children {
                if !c.ty.ends_with("_redirect") {
                    walk(c, out);
                }
            }
            return;
        }
        if ["program", "list", "pipeline"].contains(&n.ty.as_str()) {
            for c in &n.children {
                walk(c, out);
            }
            return;
        }
        out.push(n.text.clone());
    }
    let mut out = Vec::new();
    let start = if root.ty == "ERROR" && root.children.first().is_some_and(|c| c.ty == "program") { root.children[0].clone() } else { root.clone() };
    walk(&start, &mut out);
    out
}

fn path_base(s: &str) -> &str {
    s.rsplit(['/', '\\']).next().unwrap_or(s)
}

lre!(re_timeout_value, r"^\d+(?:\.\d+)?[smhd]?$", "");
lre!(re_timeout_number, r"^\d+(?:\.\d+)?[smhd]$|^\d+(?:\.\d+)?$", "");
lre!(re_neg_int, r"^-?\d+$", "");
lre!(re_dash_int, r"^-\d+$", "");
lre!(re_kill_after, r"^--(?:kill-after|signal)=[A-Za-z0-9_.+-]+$", "");
lre!(re_sig_word, r"^[A-Za-z0-9_.+-]+$", "");
lre!(re_short_ks, r"^-[ks][A-Za-z0-9_.+-]+$", "");
lre!(re_p_run, r"^-p+$", "");
lre!(re_stdbuf_opt, r"^-[ioe]$", "");
lre!(re_stdbuf_opt2, r"^-[ioe].", "");
lre!(re_stdbuf_long, r"^--(input|output|error)=", "");

pub(crate) fn timeout_index(o: &[String]) -> i64 {
    let mut i = 1;
    while i < o.len() {
        let s = o[i].as_str();
        let g = o.get(i + 1).map(String::as_str);
        if s == "--foreground" || s == "--preserve-status" || s == "--verbose" {
            i += 1;
        } else if re_kill_after().is_match(s) {
            i += 1;
        } else if (s == "--kill-after" || s == "--signal") && g.is_some_and(|g| !g.is_empty() && re_sig_word().is_match(g)) {
            i += 2;
        } else if s == "--" {
            i += 1;
            break;
        } else if s.starts_with("--") {
            return -1;
        } else if s == "-v" {
            i += 1;
        } else if (s == "-k" || s == "-s") && g.is_some_and(|g| !g.is_empty() && re_sig_word().is_match(g)) {
            i += 2;
        } else if re_short_ks().is_match(s) {
            i += 1;
        } else if s.starts_with('-') {
            return -1;
        } else {
            break;
        }
    }
    i as i64
}

fn stdbuf_index(o: &[String]) -> i64 {
    let mut i = 1;
    while i < o.len() {
        let s = &o[i];
        if re_stdbuf_opt().is_match(s) && o.get(i + 1).is_some_and(|x| !x.is_empty()) {
            i += 2;
        } else if re_stdbuf_opt2().is_match(s) || re_stdbuf_long().is_match(s) {
            i += 1;
        } else if s.starts_with('-') {
            return -1;
        } else {
            break;
        }
    }
    if i > 1 && i < o.len() { i as i64 } else { -1 }
}

fn env_index(o: &[String]) -> i64 {
    let mut i = 1;
    while i < o.len() {
        let s = &o[i];
        if s.contains('=') && !s.starts_with('-') {
            i += 1;
        } else if s == "-i" || s == "-0" || s == "-v" {
            i += 1;
        } else if s == "-u" && o.get(i + 1).is_some() {
            i += 2;
        } else if s.starts_with('-') {
            return -1;
        } else {
            break;
        }
    }
    if i < o.len() { i as i64 } else { -1 }
}

pub fn gz(argv: &[String]) -> Vec<String> {
    let mut o: Vec<String> = argv.to_vec();
    loop {
        let first = o.first().map(|s| path_base(s).to_string());
        let g = match first.as_deref() {
            Some(f @ ("time" | "nohup" | "timeout" | "nice" | "stdbuf" | "env" | "command")) => f.to_string(),
            _ => o.first().cloned().unwrap_or_default(),
        };
        if g == "time" || g == "nohup" {
            let skip = if o.get(1).map(String::as_str) == Some("--") { 2 } else { 1 };
            o = o[skip.min(o.len())..].to_vec();
        } else if g == "timeout" {
            let h = timeout_index(&o);
            if h < 0 || o.get(h as usize).is_none_or(|v| !re_timeout_value().is_match(v)) {
                return o;
            }
            o = o[h as usize + 1..].to_vec();
        } else if g == "nice" {
            let take = if o.get(1).map(String::as_str) == Some("-n") && o.get(2).is_some_and(|v| re_neg_int().is_match(v)) {
                if o.get(3).map(String::as_str) == Some("--") { 4 } else { 3 }
            } else if o.get(1).is_some_and(|v| re_dash_int().is_match(v)) {
                if o.get(2).map(String::as_str) == Some("--") { 3 } else { 2 }
            } else if o.get(1).map(String::as_str) == Some("--") {
                2
            } else {
                1
            };
            o = o[take.min(o.len())..].to_vec();
        } else if g == "stdbuf" {
            let h = stdbuf_index(&o);
            if h < 0 {
                return o;
            }
            o = o[h as usize..].to_vec();
        } else if g == "env" {
            let h = env_index(&o);
            if h < 0 {
                return o;
            }
            o = o[h as usize..].to_vec();
        } else if g == "command" {
            let mut h = 1;
            while o.get(h).is_some_and(|v| re_p_run().is_match(v)) {
                h += 1;
            }
            if o.get(h).map(String::as_str) == Some("--") {
                h += 1;
            }
            if h >= o.len() || o[h].starts_with('-') {
                return o;
            }
            o = o[h..].to_vec();
        } else if o.first().map(String::as_str) == Some("builtin") {
            let h = if o.get(1).map(String::as_str) == Some("--") { 2 } else { 1 };
            if h >= o.len() {
                return o;
            }
            o = o[h..].to_vec();
        } else if o.first().map(String::as_str) == Some("noglob") {
            if o.len() <= 1 {
                return o;
            }
            o = o[1..].to_vec();
        } else {
            return o;
        }
    }
}

fn peel(e: &[String]) -> Vec<String> {
    let mut o: Vec<String> = e.to_vec();
    loop {
        if o.first().map(String::as_str) == Some("command") {
            let mut s = 1;
            while o.get(s).is_some_and(|v| re_p_run().is_match(v)) {
                s += 1;
            }
            if o.get(s).map(String::as_str) == Some("--") {
                s += 1;
            }
            if s >= o.len() || o[s].starts_with('-') {
                return o;
            }
            o = o[s..].to_vec();
        } else if o.first().map(String::as_str) == Some("builtin") {
            let s = if o.get(1).map(String::as_str) == Some("--") { 2 } else { 1 };
            if s >= o.len() {
                return o;
            }
            o = o[s..].to_vec();
        } else if o.first().map(String::as_str) == Some("noglob") {
            if o.len() <= 1 {
                return o;
            }
            o = o[1..].to_vec();
        } else {
            return o;
        }
    }
}

fn peel_timeout(e: &[String]) -> Vec<String> {
    let mut o = peel(e);
    while o.first().map(String::as_str) == Some("timeout")
        && o.get(1).is_some_and(|v| re_timeout_value().is_match(v))
        && !["[[", "alias", "cd", "help", "history", "type"].contains(&o.get(2).map(String::as_str).unwrap_or(""))
    {
        o = o[2..].to_vec();
    }
    o
}

pub const SAFE_ENV: &[&str] = &[
    "GOEXPERIMENT", "GOOS", "GOARCH", "CGO_ENABLED", "GO111MODULE", "RUST_BACKTRACE", "RUST_LOG", "NODE_ENV", "PYTHONUNBUFFERED",
    "PYTHONDONTWRITEBYTECODE", "PYTEST_DISABLE_PLUGIN_AUTOLOAD", "PYTEST_DEBUG", "ANTHROPIC_API_KEY", "LANG", "LANGUAGE", "LC_ALL",
    "LC_CTYPE", "LC_TIME", "CHARSET", "TERM", "COLORTERM", "NO_COLOR", "FORCE_COLOR", "TZ", "LS_COLORS", "LSCOLORS", "GREP_COLOR",
    "GREP_COLORS", "GCC_COLORS", "TIME_STYLE", "BLOCK_SIZE", "BLOCKSIZE", "COLUMNS", "LINES", "CLICOLOR", "CLICOLOR_FORCE", "CI",
    "DEBIAN_FRONTEND", "GIT_TERMINAL_PROMPT",
];

lre!(re_locale_value, r#"^(['"]?)(C|POSIX|UTF-?8|[\w-]+\.UTF-?8(@\w+)?)\1$"#, "i");
lre!(re_path_like, r"^[.~]*[/\\]|[/\\][/\\]|:[/\\.]|(?:^|[/\\])\.\.(?:[/\\]|$)", "");

fn path_valued(value: &str) -> bool {
    let o = value.replace(['"', '\''], "");
    let stripped = o.replace(analyze::CMDSUB, "").replace(analyze::TRACKED, "");
    re_path_like().is_match(&o) || re_path_like().is_match(&stripped)
}

pub fn env_assignment_safe(name: &str, value: &str) -> bool {
    if value.contains(analyze::CMDSUB) {
        return false;
    }
    if ["LANG", "LC_ALL", "LC_CTYPE"].contains(&name) && (!re_locale_value().is_match(value) || ji(value)) && !(name == "LANG" && value.is_empty()) {
        return false;
    }
    if SAFE_ENV.contains(&name) {
        return !path_valued(value);
    }
    false
}

pub fn unsafe_bare_assignment(names: &[String]) -> bool {
    names.iter().any(|n| n == "PWD" || n == "OLDPWD" || n == "ANTHROPIC_API_KEY" || !SAFE_ENV.contains(&n.as_str()))
}

lre!(re_number_operand, r"^[-+]?(0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z]+|(?:[0-9]*\.)?[0-9]+([eE][-+]?[0-9]+)?)$", "");
lre!(re_printf_escape, r"%[^%a-zA-Z]*[lLhqjzZt]*\\[0-7xX]", "");
lre!(re_printf_conv, r"%[-+ 0#']*(?:[1-9.*][0-9.*]*)?[lLhqjzZt]*[diouxXeEfFgGaAn]", "");
lre!(re_printf_star, r"%[^%a-zA-Z]*\*", "");
lre!(re_printf_known, r"%(?:%|[-+ 0#']*(?:[1-9][0-9]*)?(?:b|(?:\.[0-9]*)?[scq]))", "");
lre!(re_unicode_escape, r"\\[uU]", "");
lre!(re_int_operand, r"^-?(0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z]+|[0-9]+)$", "");
lre!(re_digits, r"^\d+$", "");
lre!(re_alpha_start, r"^[a-zA-Z]", "");
lre!(re_jq_bad, r"^-[a-zA-Z]*[fL]|^--(?:from-file|rawfile|slurpfile|argfile|run-tests|library-path)|\b(?:env|include|import)\b|\bsystem\s*\(|\$(?:\s|#.*\n)*ENV\b", "");
lre!(re_jq_flag, r"^-[a-zA-Z]*[fL]", "");

const NUMERIC_TESTS: [&str; 6] = ["-eq", "-ne", "-lt", "-le", "-gt", "-ge"];

fn find_operand_flag(s: &str) -> bool {
    const FLAGS: &[&str] = &[
        "-name", "-iname", "-path", "-ipath", "-lname", "-ilname", "-regex", "-iregex", "-wholename", "-iwholename", "-samefile", "-newer",
        "-anewer", "-cnewer", "-mnewer", "-perm", "-user", "-group", "-uid", "-gid", "-size", "-type", "-xtype", "-fstype", "-inum", "-links",
        "-used", "-context", "-amin", "-cmin", "-mmin", "-atime", "-ctime", "-mtime", "-mindepth", "-maxdepth", "-printf", "-regextype", "-D",
        "-f", "-flags", "-Bnewer", "-Btime", "-Bmin", "-files0-from", "-xattrname",
    ];
    lre!(re_newer, r"^-newer[aBcm][aBcmt]$", "");
    lre!(re_gn, r"^-(?:[EHLPXdsx]*D|f|[dsx]*[EHLPX][EHLPXdsx]*f)$", "");
    FLAGS.contains(&s) || re_newer().is_match(s) || re_gn().is_match(s)
}

fn find_path_flag(s: &str) -> bool {
    lre!(re_gn, r"^-(?:[EHLPXdsx]*D|f|[dsx]*[EHLPX][EHLPXdsx]*f)$", "");
    re_gn().is_match(s)
}

fn find_path_flag_dsx(s: &str) -> bool {
    lre!(re_ks, r"^-[dsx]+f$", "");
    re_ks().is_match(s)
}

fn find_danger(s: &str) -> bool {
    ["-exec", "-execdir", "-ok", "-okdir", "-delete", "-rm", "-fprint", "-fprint0", "-fprintf", "-fls", "-files0-from"].contains(&s)
}

const STATIC_COMMANDS: &[&str] = &[
    "docker ps", "docker images", "cal", "uptime", "cat", "head", "tail", "wc", "stat", "strings", "hexdump", "od", "nl", "id", "uname", "free",
    "df", "du", "locale", "groups", "nproc", "basename", "dirname", "realpath", "cut", "paste", "tr", "column", "tac", "rev", "fold", "expand",
    "unexpand", "fmt", "comm", "cmp", "numfmt", "readlink", "diff", "true", "false", "sleep", "type", "expr", "seq", "tsort", "pr",
];

fn printf_safe(e: &[String]) -> bool {
    if e.get(1).is_some_and(|a| a.starts_with('-') && a != "--") {
        return false;
    }
    let g = if e.get(1).map(String::as_str) == Some("--") { 2 } else { 1 };
    let h = e.get(g).cloned().unwrap_or_default();
    if ji(&h) || h.contains('$') {
        return false;
    }
    let y = h.replace("%%", "");
    if re_printf_escape().is_match(&y) || re_unicode_escape().is_match(&y) {
        return false;
    }
    if re_printf_conv().is_match(&y) || re_printf_star().is_match(&y) || re_printf_known().replace_all(&h, "").contains('%') {
        for a in e.iter().skip(g + 1) {
            if a.contains('[') || a.contains('`') || a.contains("$(") || ji(a) || !re_number_operand().is_match(a) {
                return false;
            }
        }
    }
    true
}

fn static_shape(e: &[String]) -> Option<bool> {
    if e.is_empty() {
        return Some(false);
    }
    let o = e[0].as_str();
    if ["pwd", "whoami", "alias"].contains(&o) {
        return Some(e.len() == 1);
    }
    const PAIRS: &[&[&str]] = &[&["claude", "-h"], &["claude", "--help"], &["node", "-v"], &["node", "--version"], &["python", "--version"], &["python3", "--version"], &["ip", "addr"]];
    for g in PAIRS {
        if e.len() == g.len() && e.iter().zip(g.iter()).all(|(a, b)| a == b) {
            return Some(true);
        }
    }
    if STATIC_COMMANDS.iter().filter(|c| !c.contains(' ')).any(|c| *c == o) {
        return Some(true);
    }
    for g in STATIC_COMMANDS.iter().filter(|c| c.contains(' ')) {
        let h: Vec<&str> = g.split(' ').collect();
        if e.len() >= h.len() && h.iter().enumerate().all(|(i, w)| e[i] == *w) {
            if h[0] == "docker" && (docker_flag_danger(&e[1..]) || tilde_danger(&e[h.len()..]) || e[h.len()..].iter().any(|a| ji(a))) {
                return Some(false);
            }
            return Some(true);
        }
    }
    if o == "echo" {
        return Some(true);
    }
    if o == "printf" {
        return Some(printf_safe(e));
    }
    if o == "[[" {
        for g in 1..e.len() {
            let h = e[g].as_str();
            let y = e.get(g + 1).map(String::as_str);
            if (h == "-v" || h == "-R" || h == "-t") && y.is_some_and(|y| y.contains('[') || ji(y)) {
                return Some(false);
            }
            if h == "-t" && y.is_some_and(|y| !re_int_operand().is_match(y)) {
                return Some(false);
            }
            if NUMERIC_TESTS.contains(&h) {
                for r in [g.checked_sub(1).and_then(|i| e.get(i)), e.get(g + 1)].into_iter().flatten() {
                    if r.contains('[') || !re_int_operand().is_match(r) {
                        return Some(false);
                    }
                }
            }
        }
        return Some(true);
    }
    if o == "ls" {
        return Some(true);
    }
    if o == "cd" {
        return Some(e.len() <= 2);
    }
    if o == "find" {
        let mut g = false;
        let mut h = 1;
        while h < e.len() {
            let y = e[h].as_str();
            let r = g;
            g = false;
            if find_danger(y) {
                return Some(false);
            }
            if find_path_flag_dsx(y) {
                return Some(false);
            }
            if !r && find_path_flag(y) {
                g = true;
                h += 1;
                continue;
            }
            if !r && find_operand_flag(y) {
                h += 2;
                continue;
            }
            if ji(y) {
                return Some(false);
            }
            h += 1;
        }
        return Some(true);
    }
    if o == "history" {
        return Some(e.len() == 1 || (e.len() == 2 && re_digits().is_match(&e[1])));
    }
    if o == "arch" {
        return Some(e.len() == 1 || (e.len() == 2 && (e[1] == "-h" || e[1] == "--help")));
    }
    if o == "ifconfig" {
        return Some(e.len() == 1 || (e.len() == 2 && re_alpha_start().is_match(&e[1])));
    }
    if o == "jq" && e.iter().any(|g| ji(g) || re_jq_bad().is_match(g)) {
        return Some(false);
    }
    None
}

fn tilde_danger(args: &[String]) -> bool {
    lre!(re_tilde_assign, r"(?:^|[=:])~", "");
    args.iter().any(|o| re_tilde_assign().is_match(o) || (o.contains('~') && o.contains('{')))
}

fn tilde_anywhere(args: &[String]) -> bool {
    args.iter().any(|o| o.contains('~'))
}

fn docker_flag_danger(args: &[String]) -> bool {
    const OPTS: &[&str] = &["-H", "-c", "-r", "--host", "--context", "--config", "--tlscacert", "--tlscert", "--tlskey", "--url", "--connection", "--identity", "--remote", "--module", "--out"];
    args.iter().any(|o| {
        if OPTS.iter().any(|h| o == h || o.starts_with(&format!("{h}=")) || (h.len() == 2 && o.len() > 2 && o.starts_with(h))) {
            return true;
        }
        lre!(re_cluster, r"^-([A-Za-z]+)", "");
        if let Some(c) = re_cluster().captures(o).and_then(|c| c.get(1)) {
            let s = c.as_str();
            if s.len() >= 2 {
                return s.chars().any(|ch| OPTS.iter().any(|h| h.len() == 2 && h.chars().nth(1) == Some(ch)));
            }
        }
        false
    })
}

lre!(re_flag_like, r"^-[a-zA-Z0-9_-]", "");
lre!(re_digit_flag, r"^-\d+$", "");
lre!(re_only_digits, r"^\d+$", "");
lre!(re_git_sort_flag, r"^-[a-zA-Z]", "");

pub(crate) fn flag_like(e: &str) -> bool {
    e.starts_with('-') && e.len() > 1 && (re_flag_like().is_match(e) || true)
}

fn flag_value_ok(value: &str, kind: &str) -> bool {
    match kind {
        "none" => false,
        "number" => re_only_digits().is_match(value),
        "string" => true,
        "char" => value.chars().count() == 1,
        "{}" => value == "{}",
        "EOF" => value == "EOF",
        _ => false,
    }
}

fn placeholder_start(e: &str) -> bool {
    e.starts_with(analyze::CMDSUB) || e.starts_with(analyze::TRACKED) || e.starts_with(analyze::UNCERTAIN)
}

fn flag_type<'a>(flags: &'a [(&'static str, &'static str)], name: &str) -> Option<&'a str> {
    flags.iter().find(|(f, _)| *f == name).map(|(_, t)| *t)
}

const XARGS_TARGETS: &[&str] = &["echo", "printf", "wc", "grep", "egrep", "fgrep", "head", "tail"];

pub(crate) fn flags_ok(e: &[String], start: usize, spec: &super::readonly_table::Spec, command: &str) -> bool {
    let mut g = start;
    while g < e.len() {
        let mut y = e[g].clone();
        if y.is_empty() {
            g += 1;
            continue;
        }
        if command == "xargs" && (!y.starts_with('-') || y == "--") {
            if y == "--" && g + 1 < e.len() {
                g += 1;
                y = e[g].clone();
            }
            if !y.is_empty() && XARGS_TARGETS.contains(&y.as_str()) {
                break;
            }
            return false;
        }
        if y == "--" {
            if spec.respects_double_dash {
                break;
            }
            g += 1;
            continue;
        }
        if flag_like(&y) {
            let has_eq = y.contains('=');
            let mut parts = y.splitn(2, '=');
            let m = parts.next().unwrap_or("").to_string();
            let value = parts.next().unwrap_or("").to_string();
            if m.is_empty() {
                return false;
            }
            let d = flag_type(spec.flags, &m);
            let Some(d) = d else {
                if command == "git" && re_digit_flag().is_match(&m) {
                    g += 1;
                    continue;
                }
                if ["grep", "egrep", "fgrep", "rg"].contains(&command) && m.starts_with('-') && !m.starts_with("--") && m.len() > 2 {
                    let l = &m[..2];
                    let i = &m[2..];
                    if let Some(u) = flag_type(spec.flags, l) {
                        if re_only_digits().is_match(i) && (u == "number" || u == "string") {
                            if flag_value_ok(i, u) {
                                g += 1;
                                continue;
                            }
                            return false;
                        }
                    }
                }
                if m.starts_with('-') && !m.starts_with("--") && m.len() > 2 {
                    for ch in m.chars().skip(1) {
                        match flag_type(spec.flags, &format!("-{ch}")) {
                            Some("none") => {}
                            _ => return false,
                        }
                    }
                    g += 1;
                    continue;
                }
                return false;
            };
            if d == "none" {
                if has_eq {
                    return false;
                }
                g += 1;
            } else {
                let v;
                if has_eq {
                    v = value;
                    g += 1;
                } else {
                    if g + 1 >= e.len() || (!e[g + 1].is_empty() && flag_like(&e[g + 1])) {
                        return false;
                    }
                    v = e[g + 1].clone();
                    g += 2;
                }
                if placeholder_start(&v) {
                    return false;
                }
                if d == "string" && v.starts_with('-') {
                    if m == "--sort" && command == "git" && re_git_sort_flag().is_match(&v) {
                    } else {
                        return false;
                    }
                }
                if !flag_value_ok(&v, d) {
                    return false;
                }
            }
        } else {
            if ji(&y) {
                return false;
            }
            g += 1;
        }
    }
    true
}

lre!(re_format_arg, r"^[a-zA-Z]", "");

fn git_format_danger(o: &[String]) -> bool {
    lre!(re_wa, r"^--(?:ext-diff|textconv)$|^-[a-zA-Z]*[Ot]\b", "");
    let _ = re_wa;
    for s in 0..o.len() {
        let h = &o[s];
        if git_output_flag(h) {
            return true;
        }
        for g in ["--format", "--pretty", "--sort", "--group"] {
            let y: Option<String> = if h == g && s + 1 < o.len() {
                Some(o[s + 1].clone())
            } else if let Some(rest) = h.strip_prefix(&format!("{g}=")) {
                Some(rest.to_string())
            } else {
                None
            };
            let Some(y) = y else { continue };
            if tilde_danger(&[y.clone()]) || ji(&y) || git_output_flag(&y) || git_unsafe_value(&y) {
                return true;
            }
            if (g == "--format" || g == "--pretty") && git_format_unsafe(&y) {
                return true;
            }
        }
    }
    false
}

fn git_format_unsafe(e: &str) -> bool {
    if e.is_empty() {
        return false;
    }
    if e.contains('%') {
        return false;
    }
    if e.starts_with("format:") || e.starts_with("tformat:") {
        return false;
    }
    !["oneline", "short", "medium", "full", "fuller", "reference", "email", "raw"].contains(&e)
}

fn git_output_flag(e: &str) -> bool {
    lre!(re_out, r"^(?:--output(?:=|$)|-O)", "");
    re_out().is_match(e)
}

fn git_unsafe_value(_e: &str) -> bool {
    false
}

pub(crate) fn callback_dangerous(command: &str, args: &[String], whole: &str) -> bool {
    let any = |f: &dyn Fn(&String) -> bool| args.iter().any(f);
    match command {
        "git diff" => {
            let s = args.iter().position(|a| a == "--");
            let upto = s.unwrap_or(args.len());
            let h = args[..upto].iter().any(|a| a == "--submodule=short");
            any(&|g| {
                (be(g, "=") == "--submodule" && g != "--submodule=short")
                    || (be(g, "=") == "--ignore-submodules" && g != "--ignore-submodules=all" && !(g == "--ignore-submodules=dirty" && h))
            })
        }
        "git log" | "git show" | "git shortlog" | "git rev-list" | "git for-each-ref" => git_format_danger(args),
        "git reflog" => {
            let g = args.first();
            if g.is_some_and(|g| !g.is_empty() && !g.starts_with('-') && g != "show" && g != "list") {
                return true;
            }
            args.iter().any(|y| ["expire", "delete", "exists", "drop", "write"].contains(&y.as_str()))
        }
        "git ls-remote" => {
            if git_format_danger(args) {
                return true;
            }
            let mut s = false;
            let mut h = 0;
            while h < args.len() {
                let g = &args[h];
                if !s && g == "--" {
                    s = true;
                    h += 1;
                    continue;
                }
                if !s && (g.is_empty() || g.starts_with('-')) {
                    if g == "--sort" {
                        h += 1;
                    }
                    h += 1;
                    continue;
                }
                return true;
            }
            false
        }
        "git remote show" => {
            let s = args.iter().position(|a| a == "--");
            let h: Vec<&String> = args[..s.unwrap_or(args.len())].iter().collect();
            let g: Vec<&String> = match s { Some(s) => args[s + 1..].iter().collect(), None => vec![] };
            let y: Vec<&String> = h.iter().filter(|r| r.as_str() != "-n").cloned().chain(g).collect();
            if y.len() != 1 {
                return true;
            }
            if !h.iter().any(|r| r.as_str() == "-n") {
                return true;
            }
            lre!(re_remote, r"^[a-zA-Z0-9_][a-zA-Z0-9_-]*$", "");
            !re_remote().is_match(y[0])
        }
        "git remote" => any(&|s| s != "-v" && s != "--verbose"),
        "git tag" => {
            if git_format_danger(args) {
                return true;
            }
            let valued = ["--contains", "--no-contains", "--merged", "--no-merged", "--points-at", "--sort", "--format", "-n"];
            let mut h = 0;
            let mut g = false;
            let mut y = false;
            while h < args.len() {
                let r = &args[h];
                if r.is_empty() {
                    h += 1;
                    continue;
                }
                if r == "--" && !y {
                    y = true;
                    h += 1;
                    continue;
                }
                if !y && r.starts_with('-') {
                    if r == "--list" || r == "-l" {
                        g = true;
                    } else if r.as_bytes()[0] == b'-' && r.as_bytes().get(1) != Some(&b'-') && r.len() > 2 && !r.contains('=') && r[1..].contains('l') {
                        g = true;
                    }
                    if r.contains('=') {
                        h += 1;
                    } else if valued.contains(&r.as_str()) {
                        h += 2;
                    } else {
                        h += 1;
                    }
                } else {
                    if !g {
                        return true;
                    }
                    h += 1;
                }
            }
            false
        }
        "git branch" => {
            if git_format_danger(args) {
                return true;
            }
            let s = ["--contains", "--no-contains", "--points-at", "--sort"];
            let hset = ["--merged", "--no-merged"];
            let mut g = 0;
            let mut y = String::new();
            let mut r = false;
            let mut m = false;
            while g < args.len() {
                let a = &args[g];
                if a.is_empty() {
                    g += 1;
                    continue;
                }
                if a == "--" && !m {
                    m = true;
                    y.clear();
                    g += 1;
                    continue;
                }
                if !m && a.starts_with('-') {
                    if a == "--list" || a == "-l" {
                        r = true;
                    } else if a.as_bytes()[0] == b'-' && a.as_bytes().get(1) != Some(&b'-') && a.len() > 2 && !a.contains('=') && a[1..].contains('l') {
                        r = true;
                    }
                    if a.contains('=') {
                        y = be(a, "=");
                        g += 1;
                    } else if s.contains(&a.as_str()) {
                        y = a.clone();
                        g += 2;
                    } else {
                        y = a.clone();
                        g += 1;
                    }
                } else {
                    let o = hset.contains(&y.as_str());
                    if !r && !o {
                        return true;
                    }
                    g += 1;
                }
            }
            false
        }
        "sed" => !super::sed::allowed(whole, false),
        "man" => man_danger(args),
        "help" => tilde_anywhere(args) || any(&|s| s.contains('/') || s.contains('\\') || ji(s)),
        "ps" => ps_danger(args),
        "date" => {
            let s = ["-d", "--date", "-r", "--reference", "--rfc-3339"];
            let mut g = 0;
            while g < args.len() {
                let h = &args[g];
                if h.starts_with("--") && h.contains('=') {
                    g += 1;
                } else if h.starts_with('-') {
                    g += if s.contains(&h.as_str()) { 2 } else { 1 };
                } else {
                    if !h.starts_with('+') {
                        return true;
                    }
                    g += 1;
                }
            }
            false
        }
        "which" => {
            lre!(re_which, r"^(?:-[A-Za-z]+|--[a-z-]+)$", "");
            let mut s = false;
            for g in args {
                if ji(g) {
                    return true;
                }
                if s {
                    continue;
                }
                if g == "--" {
                    s = true;
                } else if g.starts_with('-') && !re_which().is_match(g) {
                    return true;
                }
            }
            false
        }
        "lsof" => lsof_danger(args),
        "tput" => {
            const S: &[&str] = &["init", "reset", "rs1", "rs2", "rs3", "is1", "is2", "is3", "iprog", "if", "rf", "clear", "flash", "mc0", "mc4", "mc5", "mc5i", "mc5p", "pfkey", "pfloc", "pfx", "pfxl", "smcup", "rmcup"];
            let mut h = 0;
            let mut y = false;
            while h < args.len() {
                let r = &args[h];
                if r == "--" {
                    y = true;
                    h += 1;
                } else if !y && r.starts_with('-') {
                    if r == "-S" {
                        return true;
                    }
                    if !r.starts_with("--") && r.len() > 2 && r.contains('S') {
                        return true;
                    }
                    h += if r == "-T" { 2 } else { 1 };
                } else {
                    if S.contains(&r.as_str()) {
                        return true;
                    }
                    h += 1;
                }
            }
            false
        }
        "ss" => ss_danger(args),
        "docker logs" | "docker inspect" => docker_flag_danger(args) || docker_dotdot(args) || tilde_danger(args) || any(&|s| ji(s)),
        "test" => {
            if args.iter().any(|s| s == "-v" || s == "-R" || s == "-a" || s == "-o" || s.contains('[')) {
                return true;
            }
            for s in 0..args.len() {
                if NUMERIC_TESTS.contains(&args[s].as_str()) {
                    for g in [s.checked_sub(1).and_then(|i| args.get(i)), args.get(s + 1)].into_iter().flatten() {
                        if !re_int_operand().is_match(g) {
                            return true;
                        }
                    }
                }
                if args[s] == "-t" {
                    if let Some(g) = args.get(s + 1) {
                        if !re_int_operand().is_match(g) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn docker_dotdot(args: &[String]) -> bool {
    lre!(re_dd, r"(?<![\w.-])\.\.(?![\w.-])|%(?:2[ef]|5c)", "i");
    args.iter().any(|o| re_dd().is_match(o))
}

fn man_danger(o: &[String]) -> bool {
    lre!(re_section, r"^[A-Za-z0-9:,]+$", "");
    let mut a = 0;
    while a < o.len() {
        let u = &o[a];
        if u == "--" || u == "-" || !u.starts_with('-') {
            break;
        }
        let z: Option<String>;
        if u == "-S" || u == "-s" {
            a += 1;
            z = Some(o.get(a).cloned().unwrap_or_default());
        } else if u.starts_with("-S=") || u.starts_with("-s=") {
            z = Some(u[2..].to_string());
        } else {
            z = None;
        }
        match z {
            None => {}
            Some(z) if re_section().is_match(&z) => {}
            Some(_) => return true,
        }
        a += 1;
    }
    let long = ["-k", "-f", "--apropos", "--whatis"];
    let mut h = false;
    for a in o {
        if a == "--" {
            break;
        }
        if !a.starts_with('-') || a == "-" {
            continue;
        }
        if a.starts_with("--") {
            if long.contains(&a.as_str()) {
                h = true;
            }
        } else if a[1..].contains(['k', 'f']) {
            h = true;
        }
    }
    let mut y = false;
    let mut r = false;
    let mut a = 0;
    while a < o.len() {
        let u = &o[a];
        if !r && u == "--" {
            r = true;
            a += 1;
            continue;
        }
        if !(r || !u.starts_with('-') || u == "-") {
            if long.contains(&u.as_str()) {
                y = true;
            } else if u == "-S" || u == "-s" {
                a += 1;
            }
            a += 1;
            continue;
        }
        r = true;
        if ji(u) {
            return true;
        }
        if h && u.starts_with('-') {
            return true;
        }
        if !y && (u.contains('/') || u.contains('\\') || u.contains('~')) {
            return true;
        }
        a += 1;
    }
    false
}

fn ps_danger(o: &[String]) -> bool {
    lre!(re_e, r"[eE]", "");
    lre!(re_dash_e, r"^-[a-zA-Z]*e", "");
    lre!(re_all_ok, r"^-[AacdeFfjlwHLTm]+$", "");
    let s = o.iter().any(|r| !(r.starts_with('-') && r.len() > 1 && re_flag_like().is_match(r)) && re_e().is_match(r));
    let g = o.iter().any(|r| re_dash_e().is_match(r));
    let h = o.iter().all(|r| r == "--forest" || re_all_ok().is_match(r));
    let y: usize = o.iter().map(|r| if r == "--forest" { 1 } else { r.chars().filter(|c| "HLTm".contains(*c)).count() }).sum();
    s || (g && !(h && y <= 1))
}

fn lsof_danger(o: &[String]) -> bool {
    lre!(re_i_at, r"^-[a-zA-Z]*i\S*@", "");
    lre!(re_i_only, r"^-[a-zA-Z]*i$", "");
    lre!(re_alpha, r"[a-zA-Z]", "");
    lre!(re_plus_ok, r"^\+(?:[DEMdew]|c\d*|f[cfgGn]*|[Lr]\d*)?$", "");
    lre!(re_dash_nonalpha, r"^-[a-zA-Z]*[^a-zA-Z]", "");
    lre!(re_digits_then, r"^\d+\D", "");
    lre!(re_dash_pick, r"^[-+][a-zA-Z]*[LSor]$", "");
    for s in 0..o.len() {
        let g = &o[s];
        if g == "+m" || g.starts_with("+m") {
            return true;
        }
        if re_i_at().is_match(g) {
            let at = g.find('@').unwrap_or(0);
            let h = be(&g[at + 1..], ":");
            if re_alpha().is_match(&h) {
                return true;
            }
        }
        if re_i_only().is_match(g) {
            let h = o.get(s + 1).cloned().unwrap_or_default();
            if h.contains('~') {
                return true;
            }
            if let Some(at) = h.find('@') {
                let y = be(&h[at + 1..], ":");
                if re_alpha().is_match(&y) {
                    return true;
                }
            }
        }
    }
    o.iter().enumerate().any(|(g, s)| {
        (s != "--" && re_dash_nonalpha().is_match(s))
            || (s.starts_with('+') && !re_plus_ok().is_match(s))
            || (re_digits_then().is_match(s) && g > 0 && re_dash_pick().is_match(&o[g - 1]))
            || ji(s)
    })
}

fn ss_danger(o: &[String]) -> bool {
    lre!(re_kw, r"^(dst|src|dport|sport|and|or|not|eq|ne|ge|le|gt|lt|autobound|state|exclude|dev|fwmark|cgroup)$", "");
    lre!(re_kw_val, r"^(state|exclude|dport|sport|dev|fwmark|cgroup)$", "");
    lre!(re_flag_val, r"^(-f|--family|-A|--query|--socket)$", "");
    lre!(re_split, r"[\s()=!<>&|,]+", "");
    lre!(re_g_z, r"[g-zG-Z]", "");
    lre!(re_a_f, r"[a-fA-F]", "");
    let mut y: Vec<String> = Vec::new();
    let mut r = false;
    let mut z = 0;
    while z < o.len() {
        let w = &o[z];
        if !r && w == "--" {
            r = true;
            z += 1;
            continue;
        }
        if !r && w.starts_with('-') {
            if re_flag_val().is_match(w) {
                z += 1;
            }
            z += 1;
            continue;
        }
        y.push(w.clone());
        z += 1;
    }
    if tilde_anywhere(&y) {
        return true;
    }
    let joined = y.join(" ");
    let mut parts: Vec<&str> = Vec::new();
    let mut last = 0;
    for (s, e) in re_split().find_all(&joined) {
        parts.push(&joined[last..s]);
        last = e;
    }
    parts.push(&joined[last..]);
    let mut u = false;
    for z in parts.into_iter().filter(|p| !p.is_empty()) {
        if u {
            u = false;
            continue;
        }
        if re_kw().is_match(z) {
            u = re_kw_val().is_match(z);
            continue;
        }
        if re_g_z().is_match(z) || (re_a_f().is_match(z) && (z.contains('.') || !z.contains(':'))) {
            return true;
        }
    }
    false
}

fn table_spec(argv: &[String]) -> Option<(&'static str, &'static super::readonly_table::Spec, usize)> {
    for (key, spec) in TABLE {
        let mut words = 0;
        if key.split(' ').all(|word| {
            words += 1;
            argv.get(words - 1).is_some_and(|arg| arg == word)
        }) {
            return Some((key, spec, words));
        }
    }
    None
}

fn table_check(text: &str) -> bool {
    let o = xd(text);
    if o.is_empty() {
        return false;
    }
    let Some((key, spec, g)) = table_spec(&o) else { return false };
    if o[0] == "git" && o.get(1).map(String::as_str) == Some("ls-remote") {
        if o.iter().any(|r| r == "-o" || r == "--server-option" || r.starts_with("--server-option=")) {
            return false;
        }
        let mut y = false;
        for a in o.iter().skip(2) {
            if a.is_empty() {
                continue;
            }
            if !y && a == "--" {
                y = true;
                continue;
            }
            if y || a == "-" || !a.starts_with('-') {
                return false;
            }
        }
    }
    for r in o.iter().skip(g) {
        if r.is_empty() {
            continue;
        }
        if r.contains('$') {
            return false;
        }
        if r.contains('{') && (r.contains(',') || r.contains("..")) {
            return false;
        }
    }
    if !flags_ok(&o, g, spec, &o[0]) {
        return false;
    }
    if let Some(rx) = spec.regex {
        if !spec_regex(rx).is_match(text) {
            return false;
        }
    }
    if spec.regex.is_none() && text.contains('`') {
        return false;
    }
    if spec.regex.is_none() && ["rg", "grep", "egrep", "fgrep"].contains(&o[0].as_str()) && text.contains(['\n', '\r']) {
        return false;
    }
    if spec.callback && callback_dangerous(key, &o[g..], text) {
        return false;
    }
    true
}

pub fn scan_expansion(e: &str) -> Option<&'static str> {
    if !e.contains(['$', '?', '*', '[']) {
        return None;
    }
    let chars: Vec<char> = e.chars().collect();
    let (mut single, mut double, mut tick, mut escaped, mut glob, mut bracket, mut word_start) = (false, false, false, false, false, false, true);
    let mut u = 0;
    while u < chars.len() {
        let z = chars[u];
        if escaped {
            escaped = false;
            word_start = false;
            u += 1;
            continue;
        }
        if z == '\\' && !single {
            if chars.get(u + 1) == Some(&'\n') {
                u += 2;
                continue;
            }
            escaped = true;
            u += 1;
            continue;
        }
        if tick {
            if z == '`' {
                tick = false;
                word_start = false;
            }
            u += 1;
            continue;
        }
        if z == '`' && !single {
            tick = true;
            word_start = false;
            u += 1;
            continue;
        }
        if z == '#' && word_start && !single && !double {
            while u < chars.len() && chars[u] != '\n' {
                u += 1;
            }
            word_start = true;
            u += 1;
            continue;
        }
        if z == '\'' && !double {
            single = !single;
            word_start = false;
            u += 1;
            continue;
        }
        if z == '"' && !single {
            double = !double;
            word_start = false;
            u += 1;
            continue;
        }
        if single {
            u += 1;
            continue;
        }
        if z == '$' {
            if let Some(n) = chars.get(u + 1) {
                if n.is_ascii_alphanumeric() || "_@*#?!$-".contains(*n) {
                    return Some("variable");
                }
            }
        }
        if double {
            u += 1;
            continue;
        }
        if " \t\n|&;()<>".contains(z) {
            bracket = false;
            word_start = true;
            u += 1;
            continue;
        }
        word_start = false;
        if z == '?' || z == '*' {
            glob = true;
            u += 1;
            continue;
        }
        if z == '[' {
            bracket = true;
            u += 1;
            continue;
        }
        if z == ']' && bracket {
            glob = true;
        }
        u += 1;
    }
    if glob { Some("glob") } else { None }
}

fn spec_regex(src: &'static str) -> &'static Re {
    static CELL: std::sync::LazyLock<Vec<(&'static str, Re)>> =
        std::sync::LazyLock::new(|| TABLE.iter().filter_map(|(_, spec)| spec.regex).map(|src| (src, re(src, ""))).collect());
    CELL.iter().find(|(known, _)| *known == src).map(|(_, compiled)| compiled).expect("spec regex comes from TABLE")
}

const SHAPES: &[(&str, &str)] = &[
    ("echo", r#"^echo(?:\s+(?:'[^']*'|"[^"$<>\n\r]*"|[^|;&`$(){}><#\\!"'\s]+))*(?:\s+2>&1)?\s*$"#),
    ("claude -h", r"^claude -h$"),
    ("claude --help", r"^claude --help$"),
    ("uniq", r"^uniq(?:\s+(?:-[a-zA-Z]+|--[a-zA-Z-]+(?:=\S+)?|-[fsw]\s+\d+))*(?:\s|$)\s*$"),
    ("pwd", r"^pwd$"),
    ("whoami", r"^whoami$"),
    ("node -v", r"^node -v$"),
    ("node --version", r"^node --version$"),
    ("python --version", r"^python --version$"),
    ("python3 --version", r"^python3 --version$"),
    ("history", r"^history(?:\s+\d+)?\s*$"),
    ("alias", r"^alias$"),
    ("arch", r"^arch(?:\s+(?:--help|-h))?\s*$"),
    ("ip addr", r"^ip addr$"),
    ("ifconfig", r"^ifconfig(?:\s+[a-zA-Z][a-zA-Z0-9_-]*)?\s*$"),
    ("jq", r#"^jq(?:\s+(?:-[a-zA-Z]+|--[a-zA-Z-]+(?:=\S+)?))*(?:\s+'[^'`]*'|\s+"[^"`]*"|\s+[^-\s'"][^\s]*)+\s*$"#),
    ("cd", r#"^cd(?:\s+(?:'[^']*'|"[^"]*"|[^\s;|&`$(){}><#\\]+))?$"#),
    ("ls", r"^ls(?:\s+(?!\s)[^<>()$`|{}&;\n\r]*)?$"),
    ("find", r"^find(?:[ \t](?:\\[()]|(?!-delete\b|-rm\b|-exec\b|-execdir\b|-ok\b|-okdir\b|-fprint0?\b|-fls\b|-fprintf\b|-files0-from\b)[^<>()$`|{}&;\n\r\s]|[ \t])+)?$"),
];

fn matches_static_shape(o: &str) -> bool {
    static NAMED: [std::sync::OnceLock<Re>; STATIC_COMMANDS.len()] = [const { std::sync::OnceLock::new() }; STATIC_COMMANDS.len()];
    static SHAPED: [std::sync::OnceLock<Re>; SHAPES.len()] = [const { std::sync::OnceLock::new() }; SHAPES.len()];
    STATIC_COMMANDS.iter().zip(&NAMED).any(|(name, cell)| {
        o.starts_with(name) && cell.get_or_init(|| re(&format!(r"^{name}(?:\s|$)[^<>()$`|{{}}&;\n\r]*$"), "")).is_match(o)
    }) || SHAPES.iter().zip(&SHAPED).any(|((head, src), cell)| o.starts_with(head) && cell.get_or_init(|| re(src, "")).is_match(o))
}

fn string_allowlist(e: &str) -> bool {
    let mut o = e.trim().to_string();
    if o.ends_with(" 2>&1") {
        o = o[..o.len() - 5].trim().to_string();
    }
    if scan_expansion(&o) == Some("variable") {
        return false;
    }
    if table_check(&o) {
        return true;
    }
    if !matches_static_shape(&o) {
        return false;
    }
    if o.starts_with("find") {
        let g: String = o.chars().filter(|c| !"'\"\\".contains(*c)).collect();
        lre!(re_find_bad, r"-delete\b|-rm\b|-exec\b|-execdir\b|-ok\b|-okdir\b|-fprint0?\b|-fls\b|-fprintf\b|-files0-from\b", "");
        if re_find_bad().is_match(&g) {
            return false;
        }
    }
    !(o.contains("git") && (re_git_c().is_match(&o) || re_git_exec_path().is_match(&o) || re_git_config_env().is_match(&o)))
}

lre!(re_git_c, r"\s-c[\s=]", "");
lre!(re_git_exec_path, r"\s--exec-path[\s=]", "");
lre!(re_git_config_env, r"\s--config-env[\s=]", "");

#[derive(Debug, Clone, PartialEq)]
pub enum RoVerdict {
    Allow,
    Passthrough { reason: String, not_read_only: Option<String> },
    Ask(String),
}

fn pass(msg: &str) -> RoVerdict {
    RoVerdict::Passthrough { reason: msg.to_string(), not_read_only: None }
}

lre!(re_tilde_user, r"^~(?!/|$)", "");
lre!(re_wrapper_prefix, r"^(?:(?:command(?:[ \t]+-p+)*|builtin)(?:[ \t]+--)?|noglob)[ \t]+(?!-)", "");
lre!(re_timeout_prefix, r"^timeout[ \t]+\d+(?:\.\d+)?[smhd]?[ \t]+", "");
lre!(re_command_word, r"^[\w./-]+$", "");
lre!(re_glob_arg, r"[*?]|\[.*\]", "");

fn contains_node(n: &super::N, tys: &[&str]) -> bool {
    tys.contains(&n.ty.as_str()) || n.children.iter().any(|c| contains_node(c, tys))
}

fn has_background(n: &super::N) -> bool {
    if !["program", "list", "pipeline", "redirected_statement"].contains(&n.ty.as_str()) {
        return false;
    }
    n.children.iter().any(|c| c.ty == "&" || has_background(c))
}

pub fn is_git(text: &str) -> bool {
    if text.starts_with("git ") || text == "git" {
        return true;
    }
    let check = |h: &[String]| h.first().map(String::as_str) == Some("git") || (h.first().map(String::as_str) == Some("xargs") && h.iter().any(|a| a == "git"));
    let stripped = strip_wrappers(text);
    let h = xd(&stripped);
    if check(&gz(&h)) {
        return true;
    }
    let y = if stripped == text { h } else { xd(&strip_time(text)) };
    check(&gz(&y))
}

fn strip_time(e: &str) -> String {
    lre!(re_time_prefix, r"^(?:time[ \t]+(?:--[ \t]+)?)+", "");
    re_time_prefix().replace_all(e, "")
}

pub fn is_cd(text: &str) -> bool {
    let stripped = strip_wrappers(text);
    let h = xd(&stripped);
    let is = |h: &[String]| matches!(h.first().map(String::as_str), Some("cd" | "pushd" | "popd" | "chdir"));
    if is(&peel(&h)) {
        return true;
    }
    let y = if stripped == text { h } else { xd(&strip_time(text)) };
    is(&peel(&y))
}

pub fn strip_wrappers(e: &str) -> String {
    super::strip::strip_wrappers(e)
}

pub fn check(command: &str, cd_before: bool) -> RoVerdict {
    super::jsre::checked(|| check_inner(command, cd_before))
        .unwrap_or_else(|_| RoVerdict::Ask(crate::permissions::UNFINISHED_CHECK_MSG.into()))
}

fn check_inner(command: &str, cd_before: bool) -> RoVerdict {
    if command.len() > MAX_COMMAND {
        return pass("Command too long for read-only analysis");
    }
    let tree = parser::parse(command).root;
    let outcome = analyze::analyze(command);
    let simple = match outcome {
        Outcome::Complex(tc) => return pass(&format!("Not a simple read-only command: {}", tc.reason)),
        Outcome::Simple(s) => s,
    };
    if let Some(t) = &tree {
        if contains_node(t, &["subshell", "compound_statement"]) {
            return pass("Not a simple read-only command: contains a subshell");
        }
        if has_background(t) {
            return pass("Not a simple read-only command: `&` defers execution past approval-time checks");
        }
    }
    if unsafe_bare_assignment(&simple.bare_assignment_names) {
        return pass("Bare assignment to a non-allowlisted environment variable can alter behavior of subsequent commands");
    }
    let u = scan_expansion(command);
    if u == Some("variable") {
        return pass("Command contains unquoted variable expansion");
    }
    if simple.uses_assigned_value || simple.later_loop_passes_differ {
        return pass("A variable or loop in this command can't be checked before it runs");
    }
    let git = simple.commands.iter().any(|c| is_git(&c.text));
    if (cd_before || simple.commands.iter().any(|c| is_cd(&c.text))) && git {
        return pass("Compound commands with cd and git require permission checks for enhanced security");
    }
    let mut last: Option<&Cmd> = None;
    let all = !simple.commands.is_empty()
        && simple.commands.iter().all(|c| {
            last = Some(c);
            command_read_only(c, u)
        });
    if all {
        return RoVerdict::Allow;
    }
    RoVerdict::Passthrough { reason: "Command is not read-only, requires further permission checks".into(), not_read_only: last.map(|c| c.text.clone()) }
}

fn command_read_only(c: &Cmd, u: Option<&str>) -> bool {
    if c.redirects.iter().any(|r| !["<", "<<", "<&", "<<<"].contains(&r.op.as_str()) && r.target != "/dev/null" && !(r.op == ">&" && re_digits().is_match(&r.target))) {
        return false;
    }
    lre!(re_net, r"^/dev/(tcp|udp)/", "");
    if c.redirects.iter().any(|r| re_net().is_match(&r.target)) {
        return false;
    }
    if c.env_vars.iter().any(|v| !env_assignment_safe(&v.name, &v.value)) {
        return false;
    }
    if c.env_vars.iter().any(|v| v.is_append) {
        return false;
    }
    if c.argv.iter().skip(1).any(|a| re_tilde_user().is_match(a)) || c.redirects.iter().any(|r| r.op == "<" && re_tilde_user().is_match(&r.target)) {
        return false;
    }
    let ze = peel_timeout(&c.argv);
    if keeps_glob(c) {
        return false;
    }
    if ["test", "[", "[["].contains(&ze.first().map(String::as_str).unwrap_or("")) && !is_double_bracket(c) && ze.iter().any(|a| placeholder_no_slash(a)) {
        return false;
    }
    if scan_expansion(&c.text) == Some("glob") || (u == Some("glob") && c.argv.iter().any(|a| re_glob_arg().is_match(a))) {
        return glob_command_ok(ze.first().map(String::as_str).unwrap_or(""));
    }
    if let Some(v) = static_shape(&ze) {
        return v;
    }
    if ze.len() != c.argv.len() && !re_command_word().is_match(ze.first().map(String::as_str).unwrap_or("")) {
        return false;
    }
    let mut je = c.text.clone();
    while re_wrapper_prefix().is_match(&je) {
        je = re_wrapper_prefix().replace_all(&je, "");
    }
    while re_timeout_prefix().is_match(&je) {
        je = re_timeout_prefix().replace_all(&je, "");
    }
    if je != c.text && xd(&je).first() != ze.first() {
        return false;
    }
    string_allowlist(&je) && xd(&c.text).len() == c.argv.len()
}

pub(crate) fn is_double_bracket(c: &Cmd) -> bool {
    lre!(re_dbl, r"^\[\[[ \t\n]", "");
    c.argv_unquoted_glob.is_none() && c.argv.first().map(String::as_str) == Some("[[") && re_dbl().is_match(&c.text)
}

fn placeholder_no_slash(a: &str) -> bool {
    placeholder_operand(a) && !a.contains('/')
}

pub(crate) fn placeholder_operand(a: &str) -> bool {
    lre!(re_sign, r"^([-+]|$)", "");
    ji(a) && re_sign().is_match(&analyze_dsr(a))
}

pub(crate) fn tilde_user(a: &str) -> bool {
    re_tilde_user().is_match(a)
}

pub(crate) fn printf_format_plain(e: &str) -> bool {
    let o = e.replace("%%", "");
    !re_unicode_escape().is_match(e) && !re_printf_escape().is_match(&o) && !re_printf_conv().is_match(&o) && !re_printf_known().replace_all(e, "").contains('%')
}

fn analyze_dsr(e: &str) -> String {
    let cut = [analyze::CMDSUB, analyze::TRACKED, analyze::UNCERTAIN].iter().filter_map(|m| e.find(m)).min().unwrap_or(e.len());
    e[..cut].to_string()
}

fn keeps_glob(c: &Cmd) -> bool {
    if is_double_bracket(c) || !analyze::may_glob(c) {
        return false;
    }
    let first = peel_timeout(&c.argv).first().cloned().unwrap_or_default();
    !glob_command_ok(&first)
}

fn glob_command_ok(name: &str) -> bool {
    const C: &[&str] = &[
        "ls", "cat", "head", "tail", "wc", "stat", "grep", "egrep", "fgrep", "diff", "du", "df", "echo", "strings", "hexdump", "od", "nl", "cut",
        "column", "tr", "tac", "rev", "cmp", "basename", "dirname", "realpath", "readlink", "sha256sum", "sha1sum", "md5sum", "cd",
    ];
    C.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_only(c: &str) -> bool {
        matches!(check(c, false), RoVerdict::Allow)
    }

    #[test]
    fn regex_failure_cannot_grant_read_only_or_poison_the_parse_cache() {
        let command = "ls regex-check";
        let result = crate::bash_ast::jsre::fail_next(|| check(command, false));
        assert!(matches!(result, RoVerdict::Ask(_)));
        assert!(read_only(command));
    }

    #[test]
    fn print_only_sed_and_flag_checked_commands_read() {
        assert!(read_only("sed -n 1p f"));
        assert!(read_only("sed -n '1,3p' f"));
        assert!(read_only("xargs -0 echo"));
        assert!(read_only("uniq -c"));
        assert!(read_only("git status"));
        assert!(read_only("git log --oneline"));
        assert!(read_only("find . -name '*.txt'"));
        assert!(read_only("timeout 5 ls"));
        assert!(read_only("LANG=C ls"));
        assert!(read_only("ps aux"));
        assert!(read_only("history"));
        assert!(read_only("readlink x"));
    }

    #[test]
    fn writes_execs_and_user_tildes_do_not() {
        assert!(!read_only("sed -i s/a/b/ f"));
        assert!(!read_only("sed 's/a/b/e' f"));
        assert!(!read_only("sed -f x f"));
        assert!(!read_only("find . -fprint x"));
        assert!(!read_only("find . -exec rm {} ;"));
        assert!(!read_only("head --flag ~root"));
        assert!(!read_only("cat f.txt ~root"));
        assert!(!read_only("git status ; touch x"));
        assert!(!read_only("PATH=/tmp ls"));
        assert!(!read_only("sh -c ls"));
        assert!(!read_only("git push"));
        assert!(!read_only("ls &"));
    }

    #[test]
    fn wrappers_peel_to_the_command_they_run() {
        assert_eq!(gz(&["timeout".into(), "5".into(), "ls".into()]), vec!["ls".to_string()]);
        assert_eq!(gz(&["nice".into(), "-n".into(), "5".into(), "rm".into(), "x".into()]), vec!["rm".to_string(), "x".to_string()]);
        assert_eq!(strip_wrappers("time ls -l"), "ls -l");
    }
}
