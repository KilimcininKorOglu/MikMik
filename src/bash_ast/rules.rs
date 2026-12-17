use super::analyze::{base_name, has_placeholder};
use super::jsre::lre;
use super::readonly;

pub fn js_trim(e: &str) -> &str {
    e.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}')
}

fn js_trim_end(e: &str) -> &str {
    e.trim_end_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}')
}

enum Kind<'a> {
    Exact(&'a str),
    Prefix(&'a str),
    Wildcard(&'a str),
}

fn kind(e: &str) -> Kind<'_> {
    if let Some(p) = e.strip_suffix(":*") {
        if !p.is_empty() && !p.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
            return Kind::Prefix(p);
        }
        return Kind::Exact(e);
    }
    let b = e.as_bytes();
    for (o, &c) in b.iter().enumerate() {
        if c == b'*' && b[..o].iter().rev().take_while(|&&x| x == b'\\').count() % 2 == 0 {
            return Kind::Wildcard(e);
        }
    }
    Kind::Exact(e)
}

pub fn exact_rule(e: &str) -> bool {
    matches!(kind(e), Kind::Exact(_))
}

pub fn tbn(e: &str) -> String {
    let mut out = String::with_capacity(e.len());
    let mut blank = false;
    for c in e.chars() {
        if c == ' ' || c == '\t' {
            blank = true;
            continue;
        }
        if blank {
            out.push(' ');
            blank = false;
        }
        out.push(c);
    }
    if blank {
        out.push(' ');
    }
    out
}

fn literal_head(e: &str) -> &str {
    let t = js_trim(e);
    let cut = t.find(['*', '\\']).unwrap_or(t.len());
    js_trim_end(&t[..cut])
}

fn ends_in_star(e: &str) -> bool {
    let o = js_trim_end(e);
    if !o.ends_with('*') {
        return false;
    }
    o.as_bytes()[..o.len() - 1].iter().rev().take_while(|&&c| c == b'\\').count() % 2 == 0
}

struct Piece {
    text: String,
    overlap: usize,
    space_or_end: bool,
}

pub fn wildcard_matches(e: &str, o: &str) -> bool {
    if e.contains('\0') {
        return false;
    }
    let c = tbn(js_trim(e));
    let p = tbn(o);
    if !p.starts_with(literal_head(&c)) {
        return false;
    }
    // `\*` and `\\` are literal; every other character is literal too once escaped.
    const STAR: char = '\u{E000}';
    const BACKSLASH: char = '\u{E001}';
    let mut g = String::with_capacity(c.len());
    let cs: Vec<char> = c.chars().collect();
    let mut m = 0;
    while m < cs.len() {
        let u = cs[m];
        if u == '\\' && m + 1 < cs.len() && (cs[m + 1] == '*' || cs[m + 1] == '\\') {
            g.push(if cs[m + 1] == '*' { STAR } else { BACKSLASH });
            m += 2;
            continue;
        }
        g.push(u);
        m += 1;
    }
    let unmark = |s: &str| s.replace(STAR, "*").replace(BACKSLASH, "\\");
    let parts = split_globstar(&g);
    let n = parts.len();
    let mut pieces: Vec<Piece> = Vec::new();
    for (mi, part) in parts.iter().enumerate() {
        let joined = format!("{}{}{}", if mi > 0 { "/" } else { "" }, part, if mi < n - 1 { "/" } else { "" });
        for (k, j) in joined.split('*').enumerate() {
            pieces.push(Piece { text: unmark(j), overlap: usize::from(mi > 0 && k == 0), space_or_end: false });
        }
    }
    if pieces.len() == 2 && pieces[1].text.is_empty() && pieces[0].text.ends_with(' ') {
        pieces[0].text.pop();
        pieces[0].space_or_end = true;
    }
    let mut z = 0usize;
    let last = pieces.len() - 1;
    for (u, piece) in pieces.iter().enumerate() {
        let from = z.saturating_sub(piece.overlap);
        if from > p.len() || !p.is_char_boundary(from) {
            return false;
        }
        let lit = piece.text.as_str();
        let end = if u == 0 {
            if !p.starts_with(lit) {
                return false;
            }
            let mut e = lit.len();
            if piece.space_or_end {
                if p[e..].starts_with(' ') {
                    e += 1;
                } else if e != p.len() {
                    return false;
                }
            }
            if u == last && e != p.len() {
                return false;
            }
            e
        } else if u == last {
            if p.len() < lit.len() || p.len() - lit.len() < from || !p.ends_with(lit) {
                return false;
            }
            p.len()
        } else {
            match p[from..].find(lit) {
                Some(at) => from + at + lit.len(),
                None => return false,
            }
        };
        z = end;
    }
    true
}

fn split_globstar(g: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let b = g.as_bytes();
    let mut i = 0;
    let mut start = 0;
    while i < b.len() {
        if b[i] == b'/' {
            let mut j = i + 1;
            let mut reps = 0;
            while b[j..].starts_with(b"**/") {
                j += 3;
                reps += 1;
            }
            if reps > 0 {
                cur.push_str(&g[start..i]);
                out.push(std::mem::take(&mut cur));
                i = j;
                start = j;
                continue;
            }
        }
        i += 1;
    }
    cur.push_str(&g[start..]);
    out.push(cur);
    out
}

const T_HE: &str = r#"(?:\\.|[^\\ '"]|'[^']*'|"(?:\\.|[^"\\])*")*"#;
lre!(re_words_then_space, &format!("^(?:{T_HE} )*"), "s");
lre!(re_one_word, &format!("^{T_HE}"), "s");
lre!(re_whole_word, &format!("^{T_HE}$"), "s");
lre!(re_plain_tail, r"^[\p{L}\p{M}\p{N}_.+\-:@%,~/]*$", "u");
lre!(re_path_like, r#"^(?:['"]|(?![0-9]+<)[\p{L}\p{M}\p{N}_.+\-:@%,~]*[</])"#, "u");
lre!(re_expands, r"[$`]|(?:^|[\\/])\.\\?[.?*[]", "");
lre!(re_env_sudo, r"^(?:env|sudo)$", "");

fn strip_xargs(e: &str) -> String {
    // `.replace(/^(?:xargs )+(?!-)/, "")`: the longest run of `xargs ` not followed by `-`.
    let mut best = 0;
    let mut at = 0;
    while e[at..].starts_with("xargs ") {
        at += 6;
        if !e[at..].starts_with('-') {
            best = at;
        }
    }
    e[best..].to_string()
}

fn head_runs_into_word(e: &str, o: &str) -> bool {
    let trimmed = js_trim(e);
    let b = trimmed.as_bytes();
    let mut k = 0;
    while k < b.len() {
        if b[k] == b'\\' && k + 1 < b.len() && (b[k + 1] == b'*' || b[k + 1] == b'\\') {
            k += 2;
        } else if b[k] == b'*' {
            break;
        } else {
            k += 1;
        }
    }
    let unescaped = {
        let t = tbn(&trimmed[..k]);
        let mut out = String::with_capacity(t.len());
        let mut it = t.chars().peekable();
        while let Some(c) = it.next() {
            if c == '\\' && matches!(it.peek(), Some('*' | '\\')) {
                out.push(it.next().unwrap_or(c));
            } else {
                out.push(c);
            }
        }
        out
    };
    let s = strip_xargs(&unescaped);
    let g = strip_xargs(&tbn(o));
    let head_words = re_words_then_space().sticky(&s, 0).map_or(0, |(_, e)| e);
    let h = &s[head_words..];
    if h.is_empty() || h.contains('=') || !g.starts_with(s.as_str()) {
        return false;
    }
    let y = &g[s.len()..];
    let whole = re_whole_word().is_match(h);
    let r = if whole { y.split(' ').next().unwrap_or("") } else { y };
    let a = format!("{h}{r}");
    let tail = if whole { re_one_word().sticky(y, 0).map(|(a, b)| &y[a..b]).filter(|w| !w.is_empty()).unwrap_or(r) } else { r };
    let last_seg = &h[h.rfind('/').map_or(0, |i| i + 1)..];
    let u = has_placeholder(&a) || re_expands().is_match(&format!("{last_seg}{tail}").replace(['\'', '"'], ""));
    if re_plain_tail().is_match(r) && !u {
        return false;
    }
    let z = readonly::xd(&s);
    let zi = z.iter().enumerate().rev().find(|(i, te)| *i + 1 < z.len() && re_env_sudo().is_match(&base_name(te))).map(|(i, _)| i);
    if zi.is_none() && re_path_like().is_match(&a) && !u {
        return false;
    }
    let from = zi.unwrap_or(0);
    let bare = s.replace(['\'', '"', '\\'], "");
    [false, true].iter().any(|&wide| {
        let words = command_words(&z[from.min(z.len())..], wide);
        words.len() <= 1 && bare.ends_with(&words.first().map(|w| w.replace(['\'', '"', '\\'], "")).unwrap_or_default())
    })
}

lre!(re_assign_word, r"^[A-Za-z_][A-Za-z0-9_]*\+?=", "");
lre!(re_dash_letters, r"^-[A-Za-z]+$", "");
lre!(re_timeout_duration, r"^\d+(?:\.\d+)?[smhd]?$", "");
lre!(re_nice_value, r"^-?\d+$", "");
lre!(re_digits, r"^\d+$", "");
lre!(re_cpu_mask, r"^(0x[\da-f]+|\d+)$", "i");

fn wrapper_value_flags(g: &str) -> Option<&'static [&'static str]> {
    Some(match g {
        "env" => &["-u", "-C", "--unset", "--chdir"],
        "sudo" => &[
            "-u", "-g", "-U", "-C", "-D", "-h", "-p", "-r", "-R", "-t", "-T", "--user", "--group", "--other-user", "--close-from", "--chdir", "--host", "--prompt", "--role", "--chroot", "--type",
            "--command-timeout", "-a", "--auth-type",
        ],
        "doas" => &["-a", "-u", "-C"],
        "pkexec" => &["--user"],
        "watch" => &["-n", "--interval", "--equexit"],
        "ionice" => &["-c", "-n", "-p", "-P", "-u", "--class", "--classdata", "--pid", "--pgid", "--uid"],
        "setsid" => &[],
        "taskset" => &["-c", "--cpu-list"],
        "chrt" => &["-p", "--pid", "-T", "-P", "-D", "--sched-runtime", "--sched-period", "--sched-deadline"],
        "strace" => &[
            "-e", "-o", "-p", "-s", "-E", "-P", "-S", "-a", "-b", "-I", "-u", "-X", "-O", "-U", "--output", "--trace", "--expr", "--attach", "--string-limit", "--env", "--trace-path", "--columns",
            "--user", "--interruptible", "--detach-on", "--const-print-style", "--summary-sort-by", "--summary-syscall-overhead", "--summary-columns",
        ],
        "ltrace" => &["-a", "-A", "-e", "-l", "-n", "-o", "-p", "-s", "-u", "-x", "-D", "-F", "--align", "--config", "--debug", "--indent", "--library", "--output", "--string-max", "-w", "--where"],
        "flock" => &["-w", "-E", "--timeout", "--wait", "--conflict-exit-code"],
        "script" => &["-E", "-T", "-m", "-o", "-O", "-B", "-I", "--echo", "--log-timing", "--logging-format", "--output-limit", "--log-out", "--log-io", "--log-in"],
        "unshare" => &["-R", "-w", "-S", "-G", "--setuid", "--setgid", "--root", "--wd", "--propagation", "--setgroups", "--monotonic", "--boottime"],
        "nsenter" => &["-t", "-S", "-G", "--target", "--setuid", "--setgid"],
        "sandbox-exec" => &["-f", "-n", "-p", "-D"],
        "exec" => &["-a"],
        "command" | "builtin" | "noglob" | "nocorrect" => &[],
        _ => return None,
    })
}

fn script_flags(g: &str) -> Option<&'static [&'static str]> {
    Some(match g {
        "env" => &["-S", "--split-string"],
        "flock" | "script" => &["-c", "--command"],
        _ => return None,
    })
}

fn positional(g: &str, e: &str) -> Option<bool> {
    Some(match g {
        "chrt" => re_digits().is_match(e),
        "taskset" => re_cpu_mask().is_match(e),
        "flock" | "script" => true,
        _ => return None,
    })
}

fn peel_timing(e: &[String]) -> Vec<String> {
    let mut o: Vec<String> = e.to_vec();
    loop {
        let s = base_name(o.first().map(String::as_str).unwrap_or(""));
        if s == "time" || s == "nohup" {
            let g = if s == "time" && o.get(1).map(String::as_str) == Some("-p") { 2 } else { 1 };
            if o.get(g).is_some_and(|a| a.starts_with('-') && a != "--") {
                return o;
            }
            let from = if o.get(g).map(String::as_str) == Some("--") { g + 1 } else { g };
            o = o.get(from..).map(<[String]>::to_vec).unwrap_or_default();
        } else if s == "timeout" {
            let g = readonly::timeout_index(&o);
            if g < 0 || !o.get(g as usize).is_some_and(|a| !a.is_empty() && re_timeout_duration().is_match(a)) {
                return o;
            }
            o = o[g as usize + 1..].to_vec();
        } else if s == "nice" && o.get(1).map(String::as_str) == Some("-n") && o.get(2).is_some_and(|a| !a.is_empty() && re_nice_value().is_match(a)) {
            let from = if o.get(3).map(String::as_str) == Some("--") { 4 } else { 3 };
            o = o.get(from..).map(<[String]>::to_vec).unwrap_or_default();
        } else {
            return o;
        }
    }
}

fn lookup_only(e: &str) -> bool {
    e.len() > 1 && e.starts_with('-') && e[1..].chars().all(|c| matches!(c, 'p' | 'v' | 'V')) && e.contains(['v', 'V'])
}

pub fn command_words(e: &[String], wide: bool) -> Vec<String> {
    let mut s: Vec<String> = e.to_vec();
    loop {
        while s.first().is_some_and(|a| re_assign_word().is_match(a)) {
            s.remove(0);
        }
        s = peel_timing(&s);
        let Some(first) = s.first() else { return s };
        let g = base_name(first);
        let Some(h) = wrapper_value_flags(&g) else { return s };
        let y = script_flags(&g);
        let takes_positional = positional(&g, "").is_some();
        let mut a = 1usize;
        let mut script: Option<String> = None;
        let mut z = false;
        while a < s.len() {
            let zw = s[a].clone();
            if zw == "--" {
                a += 1;
                if !z && takes_positional && a + 1 < s.len() && positional(&g, &s[a]) == Some(true) {
                    z = true;
                    a += 1;
                    continue;
                }
                break;
            }
            if let Some(y) = y {
                if y.contains(&zw.as_str()) && a + 1 < s.len() {
                    let v = js_trim(&s[a + 1]).to_string();
                    if !v.is_empty() {
                        script = Some(v);
                        break;
                    }
                    a += 2;
                    continue;
                }
                if let Some(te) = zw.find('=').filter(|&te| te > 0) {
                    if y.contains(&&zw[..te]) {
                        let v = js_trim(&zw[te + 1..]).to_string();
                        if !v.is_empty() {
                            script = Some(v);
                            break;
                        }
                        a += 1;
                        continue;
                    }
                }
                let chars: Vec<char> = zw.chars().collect();
                if chars.len() > 2 && chars[1] != '-' {
                    let two: String = chars[..2].iter().collect();
                    if y.contains(&two.as_str()) {
                        let rest: String = chars[2..].iter().collect();
                        let v = js_trim(&rest).to_string();
                        if !v.is_empty() {
                            script = Some(v);
                            break;
                        }
                        a += 1;
                        continue;
                    }
                }
            }
            if zw.starts_with('-') && (zw != "-" || !takes_positional) {
                if g == "command" && lookup_only(&zw) {
                    return s;
                }
                let te = h.contains(&zw.as_str())
                    || (wide && re_dash_letters().is_match(&zw) && {
                        let letters: Vec<char> = zw.chars().skip(1).collect();
                        letters.iter().position(|c| h.contains(&format!("-{c}").as_str())) == Some(letters.len() - 1)
                    });
                a += if te && a + 1 < s.len() { 2 } else { 1 };
                continue;
            }
            let assignment = if wide { (g == "env" || (g == "sudo" && !zw.starts_with('/'))) && zw.contains('=') } else { g == "env" && re_assign_word().is_match(&zw) };
            if assignment {
                a += 1;
                continue;
            }
            if !z && positional(&g, &zw) == Some(true) && a + 1 < s.len() {
                z = true;
                a += 1;
                continue;
            }
            break;
        }
        if let Some(u) = script {
            s = js_trim(&u).split(|c: char| c.is_whitespace() || c == '\u{FEFF}').filter(|w| !w.is_empty()).map(str::to_string).collect();
            if s.is_empty() {
                return e.to_vec();
            }
            continue;
        }
        if a >= s.len() {
            return s;
        }
        s = s[a..].to_vec();
    }
}

pub fn without_redirections(e: &str) -> String {
    if e.is_empty() || e.len() > readonly::MAX_COMMAND {
        return e.to_string();
    }
    let Some(root) = super::parser::parse(e).root else { return e.to_string() };
    fn walk(n: &super::N, out: &mut Vec<String>) {
        if n.ty == "comment" {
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
        if matches!(n.ty.as_str(), "program" | "list" | "pipeline") {
            for c in &n.children {
                walk(c, out);
            }
            return;
        }
        out.push(n.text.clone());
    }
    let start = if root.ty == "ERROR" && root.children.first().is_some_and(|c| c.ty == "program") { root.children[0].clone() } else { root };
    let mut a = Vec::new();
    walk(&start, &mut a);
    if a.is_empty() { e.to_string() } else { a.join(" ") }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Exact,
    Prefix { skip_compound: bool },
}

pub fn first_allow<'r, R: AsRef<str>>(rules: &'r [R], command: &str, mode: Mode) -> Option<&'r R> {
    super::jsre::checked(|| first_match(rules, command, mode, false)).unwrap_or(None)
}

/// The first deny or ask rule naming `command`. These also match the
/// command under every leading assignment, safe or not, and under the
/// wrappers those uncover (2.1.346 linux-x64 103492848, the assignment
/// pattern they strip).
pub fn first_restriction<'r, R: AsRef<str>>(rules: &'r [R], command: &str, mode: Mode) -> Option<&'r R> {
    super::jsre::checked(|| first_match(rules, command, mode, true)).unwrap_or_else(|_| rules.first())
}

fn first_match<'r, R: AsRef<str>>(rules: &'r [R], command: &str, mode: Mode, strip_all_env: bool) -> Option<&'r R> {
    if rules.is_empty() {
        return None;
    }
    let z = js_trim(command).to_string();
    let zr = without_redirections(&z);
    let base: Vec<String> = if mode == Mode::Exact { vec![z, zr] } else { vec![zr] };
    let mut cands: Vec<String> = Vec::new();
    for je in base {
        let tt = readonly::strip_wrappers(&je);
        let differs = tt != je;
        cands.push(je);
        if differs {
            cands.push(tt);
        }
    }
    if strip_all_env {
        let mut start = 0;
        while start < cands.len() {
            let end = cands.len();
            for i in start..end {
                for stripped in [super::strip::strip_all_env(&cands[i]), readonly::strip_wrappers(&cands[i])] {
                    if !cands.contains(&stripped) {
                        cands.push(stripped);
                    }
                }
            }
            start = end;
        }
    }
    let compound: Vec<(String, bool)> = match mode {
        Mode::Prefix { skip_compound: false } => cands.iter().map(|c| (c.clone(), readonly::le(c).len() > 1)).collect(),
        _ => Vec::new(),
    };
    let is_compound = |c: &str| compound.iter().find(|(k, _)| k == c).is_some_and(|(_, v)| *v);
    let mut seen: Vec<(String, String)> = Vec::new();
    for c in cands {
        if !seen.iter().any(|(k, _)| *k == c) {
            let n = tbn(&c);
            seen.push((c, n));
        }
    }
    let first_chars: Option<Vec<char>> = if seen.iter().any(|(_, n)| n.starts_with("xargs")) { None } else { Some(seen.iter().filter_map(|(_, n)| n.chars().next()).collect()) };
    // `bt == lt || bt.starts_with(lt + " ")`, without building the string.
    let heads = |bt: &str, lt: &str| bt.strip_prefix(lt).is_some_and(|rest| rest.is_empty() || rest.starts_with(' '));
    rules.iter().find(|rule| {
        let rule = rule.as_ref();
        if let (Some(tt), Some(set)) = (rule.chars().next(), &first_chars) {
            if tt.is_ascii_lowercase() && !set.contains(&tt) {
                return false;
            }
        }
        match kind(rule) {
            Kind::Exact(cmd) => seen.iter().any(|(kt, _)| cmd == kt),
            Kind::Prefix(p) => {
                let lt = tbn(p);
                match mode {
                    Mode::Exact => seen.iter().any(|(_, bt)| lt == *bt),
                    Mode::Prefix { .. } => seen.iter().any(|(kt, bt)| {
                        !is_compound(kt) && (heads(bt, &lt) || bt.strip_prefix("xargs ").is_some_and(|rest| heads(rest, &lt)))
                    }),
                }
            }
            Kind::Wildcard(pattern) => {
                if mode == Mode::Exact {
                    return false;
                }
                let mut head: Option<String> = None;
                seen.iter().any(|(kt, bt)| {
                    if is_compound(kt) {
                        return false;
                    }
                    let st = head.get_or_insert_with(|| literal_head(&tbn(pattern)).to_string());
                    if !bt.starts_with("xargs") && !bt.starts_with(st.as_str()) {
                        return false;
                    }
                    if head_runs_into_word(pattern, kt) {
                        return false;
                    }
                    if wildcard_matches(pattern, kt) {
                        return true;
                    }
                    if !ends_in_star(pattern) {
                        return false;
                    }
                    wildcard_matches(&format!("xargs {pattern}"), kt)
                })
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_failure_neither_grants_allow_nor_skips_restrictions() {
        use crate::bash_ast::jsre::fail_next;
        let rules = ["ls"];
        assert!(fail_next(|| first_allow(&rules, "ls", Mode::Exact)).is_none());
        assert!(fail_next(|| first_restriction(&rules, "command ls", Mode::Exact)).is_some());
        assert!(first_allow(&rules, "ls", Mode::Exact).is_some());
        assert!(first_restriction(&rules, "pwd", Mode::Exact).is_none());
    }

    #[test]
    fn wildcard_rule_needs_a_word_break() {
        assert!(wildcard_matches("read x *", "read x '{a,b}'"));
        assert!(wildcard_matches("read x *", "read x"));
        assert!(!wildcard_matches("bash -c 'wc -l f.txt $@ *", "bash -c 'wc -l f.txt $@\nsort f.txt'"));
        assert!(wildcard_matches("a/**/b", "a/b"));
    }

    #[test]
    fn blank_runs() {
        assert_eq!(tbn("a  b\tc d"), "a b c d");
    }
}
