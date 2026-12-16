pub(crate) mod classify;
pub(crate) mod parse;
pub(crate) mod paths;
pub(crate) mod policy;
pub(crate) mod readonly;
pub(crate) mod rules;
pub(crate) mod script;

pub(crate) use rules::{rule_covers, Mode};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal<'r> {
    Rule(&'r str),
    ProtectedRemoval(String),
}

impl Refusal<'_> {
    pub(crate) fn removal_message(path: &str) -> String {
        format!("Remove-Item on system path '{path}' is blocked. This path is protected from removal.")
    }
}

pub(crate) const REMOVAL_REASON: &str = "Removal targets a protected system path";

pub(crate) fn is_dash(c: char) -> bool {
    matches!(c, '-' | '\u{2013}' | '\u{2014}' | '\u{2015}')
}

pub(crate) fn is_quote(c: char) -> bool {
    c == '\'' || c == '"' || ('\u{2018}'..='\u{201f}').contains(&c)
}

pub(crate) fn q4(e: &str) -> String {
    e.chars().filter(|c| !is_quote(*c)).collect()
}

pub(crate) fn o_re(e: &str) -> String {
    e.trim_matches(is_quote).to_string()
}

fn quote_kind(c: char) -> Option<bool> {
    if c == '\'' || ('\u{2018}'..='\u{201b}').contains(&c) {
        Some(true)
    } else if c == '"' || ('\u{201c}'..='\u{201e}').contains(&c) {
        Some(false)
    } else {
        None
    }
}

pub(crate) fn n_we(e: &str) -> String {
    let chars: Vec<char> = e.chars().collect();
    let mut out = String::new();
    let mut open: Option<bool> = None;
    let mut h = 0;
    while h < chars.len() {
        let g = chars[h];
        if g == '`' {
            if open == Some(true) {
                out.push_str("``");
            } else if h + 1 < chars.len() {
                out.push(g);
                out.push(chars[h + 1]);
                h += 1;
            } else {
                out.push(g);
            }
            h += 1;
            continue;
        }
        let kind = quote_kind(g);
        match open {
            None => match kind {
                Some(kind) => open = Some(kind),
                None => out.push(g),
            },
            Some(current) if kind == Some(current) => {
                if h + 1 < chars.len() && quote_kind(chars[h + 1]) == Some(current) {
                    out.push(chars[h + 1]);
                    h += 1;
                } else {
                    open = None;
                }
            }
            Some(_) => out.push(g),
        }
        h += 1;
    }
    out
}

pub(crate) fn jp(e: &str) -> String {
    tm(e, &[])
}

pub(crate) fn res(e: &str) -> String {
    tm(e, &[('t', '\t'), ('n', '\n'), ('r', '\r'), ('f', '\u{c}'), ('v', '\u{b}')])
}

pub(crate) fn wcd(e: &str) -> String {
    tm(e, &[('0', '\0')])
}

fn tm(e: &str, map: &[(char, char)]) -> String {
    let chars: Vec<char> = e.chars().collect();
    let mut out = String::with_capacity(e.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '`' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let next = chars.get(i + 1).copied();
        match next {
            Some('`') => {
                out.push('`');
                i += 2;
            }
            Some('\r' | '\n') => {
                i += 1;
                while i < chars.len() && matches!(chars[i], '\r' | '\n') {
                    i += 1;
                }
                while i < chars.len() && rules_space(chars[i]) {
                    i += 1;
                }
            }
            Some('u') if chars.get(i + 2) == Some(&'{') => {
                let digits: String = chars[i + 3..].iter().take_while(|c| c.is_ascii_hexdigit()).take(6).collect();
                if !digits.is_empty() && chars.get(i + 3 + digits.chars().count()) == Some(&'}') {
                    let code = u32::from_str_radix(&digits, 16).unwrap_or(u32::MAX);
                    out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    i += 4 + digits.chars().count();
                } else {
                    out.push('u');
                    i += 2;
                }
            }
            Some(other) => {
                out.push(map.iter().find(|(from, _)| *from == other).map(|(_, to)| *to).unwrap_or(other));
                i += 2;
            }
            None => i += 1,
        }
    }
    out
}

fn rules_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

pub(crate) fn be(e: &str) -> &str {
    let mut o = e.trim_start_matches(rules::is_word_break);
    loop {
        if let Some(rest) = o.strip_prefix("<#") {
            let Some(end) = rest.find("#>") else { break };
            o = rest[end + 2..].trim_start_matches(rules::is_word_break);
        } else if o.starts_with('#') {
            let Some(end) = o.find(['\r', '\n']) else { break };
            o = o[end..].trim_start_matches(rules::is_word_break);
        } else {
            break;
        }
    }
    o
}

fn ybe(e: &str) -> String {
    e.replace(['\u{2013}', '\u{2014}', '\u{2015}'], "-")
}

pub(crate) fn ejr(e: &str) -> bool {
    e.is_empty() || e == "--%"
}

pub(crate) fn lda(e: &str) -> bool {
    let Some(first) = e.chars().next() else { return false };
    if !(is_dash(first) || first == '/') {
        return false;
    }
    let Some(colon) = e[first.len_utf8()..].find(':').map(|at| at + first.len_utf8()) else { return false };
    let post = be(&e[colon + 1..]);
    let joined = strip_continuations(post);
    let resolved = be(&joined);
    let here = |text: &str| text.starts_with('@') && text[1..].chars().next().is_some_and(is_quote);
    here(post) || here(resolved) || ybe(&jp(&q4(resolved))) == "--%"
}

pub(crate) fn strip_continuations(e: &str) -> String {
    let mut out = String::with_capacity(e.len());
    let mut chars = e.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '`' && chars.peek().is_some_and(|next| matches!(next, '\r' | '\n')) {
            while chars.peek().is_some_and(|next| matches!(next, '\r' | '\n')) {
                chars.next();
            }
            while chars.peek().is_some_and(|next| rules_space(*next)) {
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn strip_block_comments(e: &str) -> String {
    let mut out = String::with_capacity(e.len());
    let mut rest = e;
    while let Some(start) = rest.find("<#") {
        let Some(end) = rest[start + 2..].find("#>") else { break };
        out.push_str(&rest[..start]);
        out.push(' ');
        rest = &rest[start + 2 + end + 2..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn protected(word: &str, home: &str) -> bool {
    let named = |e: &str| {
        let expanded = if e == "~" || e.starts_with("~/") || e.starts_with("~\\") { format!("{home}{}", &e[1..]) } else { e.to_string() };
        let slashed = expanded.replace('\\', "/");
        let mut placed = slashed.clone();
        if cfg!(windows) {
            placed = placed.split_inclusive('/').map(|segment| trim_windows_segment(segment)).collect();
        }
        if crate::platform::is_absolute(std::path::Path::new(&placed)) {
            placed = normalize(&placed);
        }
        crate::bash_ast::rm::critical_path(&placed, home) || crate::bash_ast::rm::critical_path(&slashed, home)
    };
    let mut spellings = vec![q4(word)];
    for spelling in [o_re(word), n_we(word)] {
        if !spellings.contains(&spelling) {
            spellings.push(spelling);
        }
    }
    spellings.iter().any(|spelling| spelling.find("::").is_some_and(|at| named(&spelling[at + 2..])) || named(spelling))
}

fn trim_windows_segment(segment: &str) -> String {
    let (body, slash) = match segment.strip_suffix('/') {
        Some(body) => (body, "/"),
        None => (segment, ""),
    };
    if body == "." || body == ".." {
        return segment.to_string();
    }
    format!("{}{slash}", body.trim_end_matches(['.', ' ']))
}

fn normalize(e: &str) -> String {
    let trailing = e.ends_with('/');
    let (root, rest) = match e.find('/') {
        Some(at) if e[..at].is_empty() || e[..at].ends_with(':') => (&e[..=at], &e[at + 1..]),
        _ => ("", e),
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let mut out = format!("{root}{}", parts.join("/"));
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

pub(crate) fn refusal<'r>(command: &str, deny: &[&'r str], home: &str) -> Option<Refusal<'r>> {
    let fold = rules::Fold::current();
    let x = jp(&strip_continuations(&strip_block_comments(command)));
    let mut removes = false;
    let mut protected_word: Option<String> = None;
    for segment in x.split([';', '|', '\n', '\r', '{', '}', '(', ')', '&']) {
        let segment = segment.trim_matches(rules_space);
        if segment.is_empty() {
            continue;
        }
        let words: Vec<&str> = segment.split(rules::is_word_break).collect();
        let mut removal_seen = false;
        let kept: Vec<bool> = words.iter().map(|word| !ejr(&ybe(&q4(word))) && !lda(word)).collect();
        for (at, word) in words.iter().enumerate() {
            let unquoted = q4(word);
            if unquoted.is_empty() {
                continue;
            }
            if protected_word.is_none() && !word.starts_with(is_dash) && protected(word, home) {
                protected_word = Some((*word).to_string());
            }
            if !removal_seen && rules::canonical(&unquoted, fold) == "remove-item" {
                removes = true;
                removal_seen = true;
                for target in &words[at + 1..] {
                    if target.starts_with(is_dash) {
                        continue;
                    }
                    if protected(target, home) {
                        return Some(Refusal::ProtectedRemoval((*target).to_string()));
                    }
                }
            }
            if deny.is_empty() {
                continue;
            }
            let after = &words[at + 1..];
            let filtered: Vec<&str> = after.iter().enumerate().filter(|(index, _)| kept[at + 1 + index]).map(|(_, word)| *word).collect();
            let mut tails = vec![after.to_vec()];
            if filtered.len() != after.len() {
                tails.push(filtered);
            }
            let mut names = vec![unquoted.clone()];
            for name in [o_re(word), n_we(word)] {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            for name in &names {
                for tail in &tails {
                    let probe = std::iter::once(name.as_str()).chain(tail.iter().copied()).collect::<Vec<_>>().join(" ");
                    if let Some(rule) = deny.iter().find(|rule| rules::covers(rule, &probe, Mode::Prefix, false, fold)) {
                        return Some(Refusal::Rule(*rule));
                    }
                }
            }
        }
    }
    match (removes, protected_word) {
        (true, Some(word)) => Some(Refusal::ProtectedRemoval(word)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deny_rule_reaches_every_segment_of_an_unsplit_command() {
        let deny = ["Remove-Item:*", "git push *"];
        assert_eq!(refusal("Get-Date; Remove-Item -Recurse build", &deny, "/home/u"), Some(Refusal::Rule("Remove-Item:*")));
        assert_eq!(refusal("Get-ChildItem | ForEach-Object { rm $_ }", &deny, "/home/u"), Some(Refusal::Rule("Remove-Item:*")));
        assert_eq!(refusal("Write-Output x && 'git' push origin", &deny, "/home/u"), Some(Refusal::Rule("git push *")));
        assert_eq!(refusal("Get-ChildItem src", &deny, "/home/u"), None);
    }

    #[test]
    fn removing_a_critical_system_path_is_refused() {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let expected = Some(Refusal::ProtectedRemoval(root.to_string()));
        assert_eq!(refusal(&format!("Remove-Item -Recurse -Force {root}"), &[], "/home/u"), expected);
        assert_eq!(refusal(&format!("del {root}"), &[], "/home/u"), expected);
        assert_eq!(refusal("Remove-Item -Recurse ./build", &[], "/home/u"), None);
        assert_eq!(Refusal::removal_message("/"), "Remove-Item on system path '/' is blocked. This path is protected from removal.");
    }

    #[test]
    fn powershell_quoting_reads_as_powershell_does() {
        assert_eq!(n_we("'it''s'"), "it's");
        assert_eq!(n_we("\"a\"\"b\""), "a\"b");
        assert_eq!(jp("a``b`u{41}`\n   c"), "a`bAc");
        assert_eq!(q4("'Remove-Item'"), "Remove-Item");
        assert_eq!(o_re("\"x\"y\""), "x\"y");
    }

    #[test]
    fn the_policy_reads_powershell_rules_as_the_reference_does() {
        use crate::permissions::{Mode, PermissionPolicy, Verdict};
        let strings = |rules: &[&str]| rules.iter().map(|rule| rule.to_string()).collect::<Vec<_>>();
        let policy = PermissionPolicy::new(
            Mode::Default,
            &strings(&["PowerShell(Get-ChildItem *)", "PowerShell(Get-Date)"]),
            &strings(&["PowerShell(Remove-Item:*)"]),
            &[],
            std::path::PathBuf::from("/tmp/p"),
            vec![],
            false,
        );
        let judge = |command: &str| policy.judge("PowerShell", &serde_json::json!({"command": command}));
        assert!(matches!(judge("Get-Date"), Verdict::Allow(_)));
        assert!(!matches!(judge("Get-ChildItem src; Set-Content x y"), Verdict::Allow(_)));
        assert!(!matches!(judge("Get-Date; Invoke-WebRequest http://x"), Verdict::Allow(_)));
        match judge("Get-Date; rm -Recurse build") {
            Verdict::Deny(denial) => assert_eq!(denial.message, "Permission to use PowerShell with command Get-Date; rm -Recurse build has been denied."),
            other => panic!("{other:?}"),
        }
    }
}
