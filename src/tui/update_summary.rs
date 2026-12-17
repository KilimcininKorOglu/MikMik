use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use regex::Regex;
use std::sync::LazyLock;

use super::markdown::Theme;

static BUG_FIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(fix(ed|es)?|resolve[ds]?|correct(ed|s)?|prevent(ed|s)?|(\S+\s+){0,2}no longer|revert(ed|s)?|bug fix(es)?)\b").unwrap()
});
static FEATURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(add(ed|s)?|new|introduce[ds]?|support(ed|s)?|launch(ed|es)?|ship(ped|s)?|enable[ds]?)\b").unwrap());
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[[^\]]+\]\s*").unwrap());
static SCOPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9 /._`-]{1,40}:\s*").unwrap());
static ROLLUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(various )?bug ?fixes\b.*\bimprovements$").unwrap());
static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$").unwrap());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Feature,
    BugFix,
    Other,
    BugFixRollup,
}

fn kind_of(text: &str) -> Kind {
    if BUG_FIX.is_match(text) || text.contains("regression") {
        Kind::BugFix
    } else if FEATURE.is_match(text) {
        Kind::Feature
    } else {
        Kind::Other
    }
}

pub(super) fn classify(entry: &str) -> Kind {
    let head: String = {
        let mut units = 0;
        entry.chars().take_while(|ch| {
            units += ch.len_utf16();
            units <= 500
        }).collect()
    };
    let lowered = head.trim().to_lowercase();
    if ROLLUP.is_match(&lowered) {
        return Kind::BugFixRollup;
    }
    match kind_of(&lowered) {
        Kind::Other => {
            let untagged = TAG.replace(&lowered, "");
            kind_of(&SCOPE.replace(&untagged, ""))
        }
        kind => kind,
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub(super) fn counts(kinds: impl Iterator<Item = Kind>) -> Vec<String> {
    let (mut features, mut fixes, mut other) = (0, 0, 0);
    for kind in kinds {
        match kind {
            Kind::Feature => features += 1,
            Kind::BugFix => fixes += 1,
            Kind::Other => other += 1,
            Kind::BugFixRollup => {}
        }
    }
    let mut parts = Vec::new();
    if features > 0 {
        parts.push(plural(features, "feature", "features"));
    }
    if fixes > 0 {
        parts.push(plural(fixes, "fix", "fixes"));
    }
    if other > 0 {
        let (one, many) = if parts.is_empty() { ("change", "changes") } else { ("other change", "other changes") };
        parts.push(plural(other, one, many));
    }
    parts
}

fn summary(entries: &[String]) -> Option<String> {
    let mut kinds = entries.iter().filter(|entry| !entry.trim().is_empty()).map(|entry| classify(entry)).peekable();
    kinds.peek()?;
    let parts = counts(kinds);
    Some(if parts.is_empty() { "Updated to latest".to_string() } else { format!("Updated: {}", parts.join(", ")) })
}

pub(super) fn coerce(version: &str) -> Option<(u64, u64, u64)> {
    let start = version.find(|ch: char| ch.is_ascii_digit())?;
    let mut parts = version[start..].split('.');
    let number = |part: Option<&str>| -> Option<u64> {
        let digits: String = part?.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() { None } else { digits.parse().ok() }
    };
    let major = number(parts.next())?;
    let minor = number(parts.next()).unwrap_or(0);
    let patch = number(parts.next()).unwrap_or(0);
    Some((major, minor, patch))
}

pub(super) fn sections(text: &str) -> Vec<((u64, u64, u64), Vec<String>)> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for section in text.split("\n## ").enumerate().filter_map(|(index, part)| {
        if index == 0 { part.strip_prefix("## ") } else { Some(part) }
    }) {
        let mut lines = section.trim().lines();
        let Some(heading) = lines.next().filter(|heading| !heading.is_empty()) else { continue };
        let name = heading.split(" - ").next().unwrap_or(heading).trim();
        if name.is_empty() {
            continue;
        }
        let notes: Vec<String> = lines
            .filter(|line| line.trim().starts_with("- "))
            .map(|line| line.trim()[2..].trim().to_string())
            .filter(|note| !note.is_empty())
            .collect();
        if notes.is_empty() || !VERSION.is_match(name) {
            continue;
        }
        let Some(version) = coerce(name) else { continue };
        if !seen.insert(version) {
            continue;
        }
        out.push((version, notes));
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out
}

fn entries_since(text: &str, last_seen: &str, current: &str) -> Vec<String> {
    let (Some(seen), Some(current)) = (coerce(last_seen), coerce(current)) else { return Vec::new() };
    sections(text)
        .into_iter()
        .filter(|(version, _)| *version > seen && *version <= current)
        .flat_map(|(_, notes)| notes)
        .collect()
}

fn newer_than_seen(last: Option<&str>, current: &str) -> bool {
    if !VERSION.is_match(current) {
        return false;
    }
    match last.filter(|last| VERSION.is_match(last)) {
        None => true,
        Some(last) => coerce(current) > coerce(last),
    }
}

fn compute(last_seen: Option<&str>, forced: Option<&str>, current: &str) -> Option<String> {
    if let Some(forced) = forced {
        if VERSION.is_match(forced) {
            return summary(&entries_since(crate::bundled_assets::CHANGELOG_MD.text(), forced, current));
        }
        if matches!(forced.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on") {
            return summary(&sections(crate::bundled_assets::CHANGELOG_MD.text()).into_iter().next().map(|(_, notes)| notes).unwrap_or_default());
        }
    }
    let last = last_seen.filter(|last| VERSION.is_match(last))?;
    if !newer_than_seen(Some(last), current) {
        return None;
    }
    summary(&entries_since(crate::bundled_assets::CHANGELOG_MD.text(), last, current))
}

#[derive(Default)]
pub(super) struct Startup {
    pub summary: Option<String>,
    pub previous: Option<String>,
    pub mark_seen: bool,
}

pub(super) fn at_startup(resumed: bool, teammate: bool) -> Startup {
    if resumed || teammate || crate::bg_rv::background_session() {
        return Startup::default();
    }
    let root = crate::config::read_global_root();
    let last = root.get("lastReleaseNotesSeen").and_then(serde_json::Value::as_str);
    let current = crate::config::VERSION;
    let mark_seen = newer_than_seen(last, current);
    let forced = crate::runtime_env::var("CLAUDE_CODE_FORCE_FIRST_LAUNCH").ok();
    let previous = forced.as_deref().filter(|s| VERSION.is_match(s))
        .or_else(|| last.filter(|s| mark_seen && VERSION.is_match(s)));
    Startup {
        summary: if crate::demo_mode::demo_version().is_some() { None } else { compute(last, forced.as_deref(), current) },
        previous: previous.map(str::to_owned),
        mark_seen,
    }
}

pub(super) fn lines(summary: &str, theme: &Theme) -> Vec<Line<'static>> {
    let action = super::hit::Target { look: super::hit::Look::Button, action: super::hit::Action::Changelog, list: None };
    let link_style = theme.dim_style().add_modifier(Modifier::UNDERLINED).patch(super::hit::mark(action));
    vec![
        Line::from(vec![Span::raw("  "), Span::styled(summary.to_string(), Style::default().add_modifier(Modifier::BOLD))]),
        Line::from(vec![Span::raw("  "), Span::styled("/changelog", link_style), Span::styled(" for details", theme.dim_style())]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_counts_features_fixes_and_other_changes() {
        let entries: Vec<String> = [
            "Added a thing",
            "Fixed a crash",
            "[VSCode] Fixed the panel",
            "Windows: added support for x",
            "Improved the startup",
            "Bug fixes and reliability improvements",
            "  ",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(summary(&entries).as_deref(), Some("Updated: 2 features, 2 fixes, 1 other change"));
        assert_eq!(summary(&["Improved x".to_string()]).as_deref(), Some("Updated: 1 change"));
        assert_eq!(summary(&["Various bug fixes and improvements".to_string()]).as_deref(), Some("Updated to latest"));
        assert_eq!(summary(&[]), None);
    }

    #[test]
    fn entries_come_from_versions_after_the_last_seen_one() {
        let text = "# Changelog\n\n## 2.1.3\n\n- Added c\n\n## 2.1.2 - date\n\n- Fixed b\n- Added b\n\n## 2.1.1\n\n- Added a\n";
        assert_eq!(entries_since(text, "2.1.1", "2.1.3"), vec!["Added c", "Fixed b", "Added b"]);
        assert_eq!(entries_since(text, "2.1.2", "2.1.2"), Vec::<String>::new());
        assert!(newer_than_seen(Some("2.1.336"), "2.1.337"));
        assert!(!newer_than_seen(Some("2.1.337"), "2.1.337"));
        assert_eq!(compute(None, None, "2.1.337"), None);
        assert_eq!(compute(Some("2.1.337"), None, "2.1.337"), None);
        assert!(compute(Some("2.1.330"), None, "2.1.337").is_some_and(|text| text.starts_with("Updated")));
    }

}
