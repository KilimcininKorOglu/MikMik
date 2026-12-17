use crate::bash_ast::rules::wildcard_matches;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Exact,
    Prefix,
}

pub(crate) fn is_word_break(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{85}' | '\u{a0}' | '\u{1680}' | '\u{180e}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}')
}

fn is_space(c: char) -> bool {
    c == '\u{85}' || c == '\u{180e}' || c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

pub(crate) fn mt(e: &str) -> &str {
    e.trim_end_matches(is_space).trim_start_matches(is_space)
}

pub(crate) fn tn(e: &str) -> String {
    let start = e.len() - e.trim_start_matches(is_space).len();
    let mut s = if e[..start].contains(['\u{85}', '\u{180e}']) { &e[start..] } else { e };
    let end = s.trim_end_matches(is_space).len();
    if s[end..].contains(['\u{85}', '\u{180e}']) {
        s = &s[..end];
    }
    s.to_string()
}

fn dt(e: &str) -> String {
    let start = e.len() - e.trim_start_matches(is_space).len();
    let (head, rest) = e.split_at(start);
    let mut out = if head.contains(['\u{85}', '\u{180e}']) { head.replace(['\u{85}', '\u{180e}'], "") + rest } else { e.to_string() };
    let end = out.trim_end_matches(is_space).len();
    if out[end..].contains(['\u{85}', '\u{180e}']) {
        let tail = out[end..].replace(['\u{85}', '\u{180e}'], "");
        out.truncate(end);
        out.push_str(&tail);
    }
    out
}

#[derive(Clone, Copy)]
pub(crate) struct Fold(bool);

impl Fold {
    pub(crate) const LOWER: Fold = Fold(false);

    pub(crate) fn current() -> Self {
        Fold(crate::config::growthbook_safe_gate("tengu_steady_treehouse", true))
    }

    pub(crate) fn apply(self, e: &str) -> String {
        if self.0 {
            e.to_lowercase().to_uppercase().to_lowercase()
        } else {
            e.to_lowercase()
        }
    }
}

pub(crate) fn eci(e: &str) -> &str {
    let Some(at) = e.rfind('\\') else { return e };
    let drive = e.len() >= 2 && e.as_bytes()[0].is_ascii_alphabetic() && e.as_bytes()[1] == b':';
    if drive || e.starts_with("\\\\") || e.starts_with(".\\") || e.starts_with("..\\") {
        return e;
    }
    let last = &e[at + 1..];
    if last.is_empty() { e } else { last }
}

pub(crate) const ALIASES: &[(&str, &str)] = &[
    ("ls", "Get-ChildItem"), ("dir", "Get-ChildItem"), ("gci", "Get-ChildItem"), ("cat", "Get-Content"), ("type", "Get-Content"),
    ("gc", "Get-Content"), ("cd", "Set-Location"), ("sl", "Set-Location"), ("chdir", "Set-Location"), ("pushd", "Push-Location"),
    ("popd", "Pop-Location"), ("pwd", "Get-Location"), ("gl", "Get-Location"), ("gi", "Get-Item"), ("gp", "Get-ItemProperty"),
    ("ni", "New-Item"), ("mkdir", "New-Item"), ("md", "New-Item"), ("ri", "Remove-Item"), ("del", "Remove-Item"),
    ("rd", "Remove-Item"), ("rmdir", "Remove-Item"), ("rm", "Remove-Item"), ("erase", "Remove-Item"), ("mi", "Move-Item"),
    ("mv", "Move-Item"), ("move", "Move-Item"), ("ci", "Copy-Item"), ("cp", "Copy-Item"), ("copy", "Copy-Item"),
    ("cpi", "Copy-Item"), ("si", "Set-Item"), ("rni", "Rename-Item"), ("ren", "Rename-Item"), ("ps", "Get-Process"),
    ("gps", "Get-Process"), ("kill", "Stop-Process"), ("spps", "Stop-Process"), ("start", "Start-Process"), ("saps", "Start-Process"),
    ("sajb", "Start-Job"), ("ipmo", "Import-Module"), ("echo", "Write-Output"), ("write", "Write-Output"), ("sleep", "Start-Sleep"),
    ("help", "Get-Help"), ("man", "Get-Help"), ("gcm", "Get-Command"), ("gsv", "Get-Service"), ("gv", "Get-Variable"),
    ("sv", "Set-Variable"), ("h", "Get-History"), ("history", "Get-History"), ("iex", "Invoke-Expression"), ("iwr", "Invoke-WebRequest"),
    ("irm", "Invoke-RestMethod"), ("icm", "Invoke-Command"), ("ii", "Invoke-Item"), ("iwmi", "Invoke-WmiMethod"), ("icim", "Invoke-CimMethod"),
    ("nsn", "New-PSSession"), ("etsn", "Enter-PSSession"), ("exsn", "Exit-PSSession"), ("gsn", "Get-PSSession"), ("rsn", "Remove-PSSession"),
    ("cls", "Clear-Host"), ("clear", "Clear-Host"), ("select", "Select-Object"), ("where", "Where-Object"), ("foreach", "ForEach-Object"),
    ("%", "ForEach-Object"), ("?", "Where-Object"), ("measure", "Measure-Object"), ("ft", "Format-Table"), ("fl", "Format-List"),
    ("fw", "Format-Wide"), ("oh", "Out-Host"), ("ogv", "Out-GridView"), ("gmo", "Get-Module"), ("ac", "Add-Content"),
    ("clc", "Clear-Content"), ("tee", "Tee-Object"), ("epcsv", "Export-Csv"), ("sp", "Set-ItemProperty"), ("rp", "Remove-ItemProperty"),
    ("cli", "Clear-Item"), ("epal", "Export-Alias"), ("sls", "Select-String"),
];

pub(crate) fn canonical(e: &str, fold: Fold) -> String {
    let mut n = fold.apply(e);
    if !n.contains(['\\', '/']) {
        for ext in [".exe", ".cmd", ".bat", ".com"] {
            if n.ends_with(ext) {
                n.truncate(n.len() - ext.len());
                break;
            }
        }
    }
    match ALIASES.iter().find(|(alias, _)| *alias == n) {
        Some((_, cmdlet)) => cmdlet.to_lowercase(),
        None => n,
    }
}

fn split_first(e: &str) -> (&str, String) {
    let cut = e.find(is_word_break).unwrap_or(e.len());
    let rest = &e[cut..];
    let trimmed = rest.trim_start_matches(is_space);
    let rest = if trimmed.len() == rest.len() { rest.to_string() } else { format!(" {trimmed}") };
    (&e[..cut], rest)
}

enum Kind {
    Exact(String),
    Prefix(String),
    Wildcard(String),
}

fn kind(rule: &str) -> Kind {
    let e = dt(rule);
    if let Some(prefix) = e.strip_suffix(":*") {
        if !prefix.is_empty() && !prefix.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
            return Kind::Prefix(dt(prefix));
        }
    }
    let bytes = e.as_bytes();
    let wild = bytes.iter().enumerate().any(|(at, &c)| c == b'*' && bytes[..at].iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 0);
    if wild {
        return Kind::Wildcard(e);
    }
    Kind::Exact(tn(rule))
}

pub(crate) fn rule_text(rule: &str) -> (&'static str, String) {
    let e = dt(rule);
    if let Some(prefix) = e.strip_suffix(":*") {
        if !prefix.is_empty() && !prefix.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
            return ("prefix", prefix.to_string());
        }
    }
    match kind(&e) {
        Kind::Wildcard(pattern) => ("wildcard", pattern),
        _ => ("exact", e),
    }
}

pub(crate) fn rule_covers(rule: &str, command: &str, mode: Mode, allow: bool) -> bool {
    crate::bash_ast::jsre::checked(|| covers(rule, command, mode, allow, Fold::current())).unwrap_or(!allow)
}

pub(crate) fn covers(rule: &str, command: &str, mode: Mode, allow: bool, fold: Fold) -> bool {
    let m = mt(command);
    let same = |a: &str, b: &str| fold.apply(a) == fold.apply(b);
    let starts = |a: &str, b: &str| fold.apply(a).starts_with(&fold.apply(b));
    let wild = |pattern: &str, text: &str| wildcard_matches(&fold.apply(pattern), &fold.apply(text));
    let (first, w) = split_first(m);
    let l = canonical(eci(first), fold);
    let v = format!("{l}{w}");
    let rule_head = |text: &str| {
        let (head, rest) = split_first(text);
        let head = if allow { head } else { eci(head) };
        (canonical(head, fold) == l).then_some(rest)
    };
    let kind = kind(rule);
    let direct = |q: &str| match &kind {
        Kind::Exact(command) => same(command, q),
        Kind::Prefix(prefix) => match mode {
            Mode::Exact => same(prefix, q),
            Mode::Prefix => same(q, prefix) || starts(q, &format!("{prefix} ")),
        },
        Kind::Wildcard(pattern) => mode == Mode::Prefix && wild(pattern, q),
    };
    if direct(m) || direct(&v) {
        return true;
    }
    match &kind {
        Kind::Exact(command) => rule_head(command).is_some_and(|rest| same(&rest, &w)),
        Kind::Prefix(prefix) => rule_head(prefix).is_some_and(|rest| {
            let j = format!("{l}{rest}");
            match mode {
                Mode::Exact => same(&j, &v),
                Mode::Prefix => same(&v, &j) || starts(&v, &format!("{j} ")),
            }
        }),
        Kind::Wildcard(pattern) => mode == Mode::Prefix && rule_head(pattern).is_some_and(|rest| wild(&format!("{l}{rest}"), &v)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covers(rule: &str, command: &str, mode: Mode, allow: bool) -> bool {
        super::covers(rule, command, mode, allow, Fold(true)) && super::covers(rule, command, mode, allow, Fold(false))
    }

    #[test]
    fn an_allow_rule_covers_only_the_whole_command() {
        assert!(covers("Get-ChildItem", "Get-ChildItem", Mode::Exact, true));
        assert!(covers("Get-ChildItem", "  get-childitem  ", Mode::Exact, true));
        assert!(covers("Get-ChildItem src", "ls src", Mode::Exact, true), "an alias reads as its cmdlet");
        assert!(covers("git status", "git.exe status", Mode::Exact, true));
        assert!(!covers("Get-ChildItem", "Get-ChildItem; Remove-Item -Recurse C:\\", Mode::Exact, true));
        assert!(!covers("Get-ChildItem *", "Get-ChildItem src; Remove-Item x", Mode::Exact, true));
        assert!(!covers("Get-ChildItem *", "Get-ChildItem src", Mode::Exact, true));
        assert!(covers("npm test:*", "npm test", Mode::Exact, true));
        assert!(!covers("npm test:*", "npm test --watch", Mode::Exact, true));
    }

    #[test]
    fn deny_and_ask_rules_read_prefixes_and_wildcards() {
        assert!(covers("Remove-Item:*", "Remove-Item -Recurse build", Mode::Prefix, false));
        assert!(covers("Remove-Item:*", "rm -Recurse build", Mode::Prefix, false));
        assert!(covers("Remove-Item:*", "Microsoft.PowerShell.Management\\Remove-Item x", Mode::Prefix, false));
        assert!(!covers("Remove-Item:*", "Remove-ItemProperty x", Mode::Prefix, false));
        assert!(covers("git push *", "GIT PUSH origin main", Mode::Prefix, false));
        assert!(!covers("git push *", "git pull", Mode::Prefix, false));
        assert!(covers("Stop-Process", "kill", Mode::Prefix, false));
    }
}
