use super::jsre::{lre, re, Re};
use super::readonly::env_assignment_safe;

pub fn drop_comment_lines(e: &str) -> String {
    if !e.contains('#') {
        return e.to_string();
    }
    let kept: Vec<&str> = e.split('\n').filter(|g| !g.trim().starts_with('#')).collect();
    if kept.is_empty() {
        return e.to_string();
    }
    kept.join("\n")
}

fn drop_leading_comment(e: &str) -> String {
    lre!(re_comment, r"^[^\S\n]*#", "");
    if re_comment().is_match(e) {
        match e.find('\n') {
            Some(i) => e[i + 1..].to_string(),
            None => String::new(),
        }
    } else {
        e.to_string()
    }
}

lre!(re_env_prefix, r"^([A-Za-z_][A-Za-z0-9_]*)=([A-Za-z0-9_./:-]+)[ \t]+", "");
lre!(re_any_env_prefix, r#"^([A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?)\+?=((?:'[^'\n\r]*'|"(?:\\.|[^"$`\\\n\r])*"|\\.|[^ \t\n\r$`;|&()<>\\\\'"])*)[ \t]+"#, "");

/// The command under every leading assignment, safe or not: what a deny or
/// ask rule is matched against (2.1.346 linux-x64 103492848).
pub fn strip_all_env(e: &str) -> String {
    let mut r = e.to_string();
    let mut a = String::new();
    while r != a {
        a = r.clone();
        r = drop_comment_lines(&r);
        if let Some((0, end)) = re_any_env_prefix().find_from(&r, 0) {
            r = r[end..].to_string();
        }
    }
    super::rules::js_trim(&r).to_string()
}

fn wrapper_prefixes() -> &'static [Re] {
    static CELL: std::sync::LazyLock<Vec<Re>> = std::sync::LazyLock::new(|| {
        [
            r"^timeout[ \t]+(?:(?:--(?:foreground|preserve-status|verbose)|--(?:kill-after|signal)=[A-Za-z0-9_.+-]+|--(?:kill-after|signal)[ \t]+[A-Za-z0-9_.+-]+|-v|-[ks][ \t]+[A-Za-z0-9_.+-]+|-[ks][A-Za-z0-9_.+-]+)[ \t]+)*(?:--[ \t]+)?\d+(?:\.\d+)?[smhd]?[ \t]+",
            r"^time[ \t]+(?:--[ \t]+)?",
            r"^nice(?:[ \t]+-n[ \t]+-?\d+|[ \t]+-\d+)?[ \t]+(?:--[ \t]+)?",
            r"^stdbuf(?:[ \t]+-[ioe][LN0-9]+)+[ \t]+(?:--[ \t]+)?",
            r"^nohup[ \t]+(?:--[ \t]+)?",
            r"^command(?:[ \t]+-p+)*(?:[ \t]+--)?[ \t]+(?!-)",
            r"^builtin(?:[ \t]+--)?[ \t]+(?!-)",
            r"^noglob[ \t]+(?!-)",
        ]
        .iter()
        .map(|s| re(s, ""))
        .collect()
    });
    CELL.as_slice()
}

fn unquote_first_word(z: &str) -> String {
    let word_len = z.find(|c: char| c.is_whitespace()).unwrap_or(z.len());
    if word_len == 0 {
        return z.to_string();
    }
    let word = &z[..word_len];
    let chars: Vec<char> = word.chars().collect();
    let mut quote: Option<char> = None;
    let mut dangling = false;
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        dangling = false;
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    out.push(c);
                }
            }
            Some('"') => {
                if c == '\\' {
                    match chars.get(i + 1) {
                        Some(&n) if n == '$' || n == '`' || n == '"' || n == '\\' => {
                            out.push(n);
                            i += 1;
                        }
                        None => dangling = true,
                        Some(_) => out.push(c),
                    }
                } else if c == '"' {
                    quote = None;
                } else {
                    out.push(c);
                }
            }
            _ => {
                if c == '\\' {
                    match chars.get(i + 1) {
                        None => dangling = true,
                        Some(&n) => {
                            out.push(n);
                            i += 1;
                        }
                    }
                } else if c == '"' || c == '\'' {
                    quote = Some(c);
                } else {
                    out.push(c);
                }
            }
        }
        i += 1;
    }
    if quote.is_some() || dangling || out == word {
        return z.to_string();
    }
    format!("{out}{}", &z[word_len..])
}

pub fn strip_wrappers(e: &str) -> String {
    let y = |z: &str| drop_leading_comment(z);
    let mut r = drop_comment_lines(e);
    let mut a = String::new();
    while r != a {
        a = r.clone();
        if let Some(c) = re_env_prefix().captures(&r) {
            let whole = c.get(0).unwrap().as_str().len();
            if env_assignment_safe(c.get(1).unwrap().as_str(), c.get(2).unwrap().as_str()) {
                r = y(&r[whole..]);
            }
        }
    }
    r = unquote_first_word(&r);
    a.clear();
    while r != a {
        a = r.clone();
        for z in wrapper_prefixes() {
            if let Some((0, end)) = z.find_from(&r, 0) {
                r = r[end..].to_string();
            }
        }
        if r != a {
            r = unquote_first_word(&y(&r));
        }
    }
    r.trim().to_string()
}
