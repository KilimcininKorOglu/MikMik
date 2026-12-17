pub const WINDOW_DOCS: &str = "https://code.claude.com/docs/en/model-config#correct-the-window-for-a-gateway-or-custom-model-id";

const ALIASES: [&str; 9] = ["sonnet", "opus", "haiku", "fable", "best", "sonnet[1m]", "opus[1m]", "fable[1m]", "opusplan"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub model: String,
    pub window: u64,
    pub suggestion: Option<String>,
    pub text: String,
    pub detail: String,
}

pub fn notice(model: &str) -> Option<Notice> {
    super::unknown_model_window(model)?;
    if crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT") || !crate::compact::auto_enabled() {
        return None;
    }
    let env_window = crate::runtime_env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW").ok().and_then(|value| value.trim().parse::<u64>().ok()).filter(|window| *window > 0);
    if env_window.is_some() || crate::compact::settings_window(model).is_some() {
        return None;
    }
    Some(compose(model, crate::config::context_window(model), suggestion(model, first_party_anthropic())))
}

fn compose(model: &str, window: u64, suggestion: Option<String>) -> Notice {
    let shown = super::access::shown(model);
    let label = window_label(window);
    let text = match &suggestion {
        Some(suggested) => format!("Claude Code doesn't recognize the model \"{shown}\". Did you mean \"{suggested}\"?"),
        None => format!("Claude Code doesn't recognize the model \"{shown}\", so it assumes a context window of {label} tokens. Update Claude Code, or see {WINDOW_DOCS} to set the window."),
    };
    let smaller = window < 1_000_000;
    let mut remedies = vec!["set CLAUDE_CODE_MAX_CONTEXT_TOKENS to its real window"];
    if !smaller {
        remedies.push("set a smaller auto-compact window with /autocompact");
    }
    let remedy = format!("; if the model accepts {}, {}", if smaller { "more" } else { "less" }, remedies.join(", or "));
    let detail = format!(
        "\"{model}\" isn't described by this version's model catalog; update Claude Code, or map it with behavesAs on a modelPicker row (or modelOverrides, if it is a provider id of a model this version knows). Until then auto-compact keeps this session within {label} tokens (the context window it assumes){remedy}; CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT=1 restores the previous wait-for-the-API behavior."
    );
    Notice { model: model.to_string(), window, suggestion, text, detail }
}

pub fn window_label(tokens: u64) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    let mut unit = 1000u64;
    for suffix in ['k', 'm', 'b', 't'] {
        let tenths = (tokens * 10 + unit / 2) / unit;
        if tenths < 10_000 {
            return format!("{}.{}{suffix}", tenths / 10, tenths % 10).replacen(".0", "", 1);
        }
        unit *= 1000;
    }
    tokens.to_string()
}

fn first_party_anthropic() -> bool {
    if crate::tips::provider() != "firstParty" {
        return false;
    }
    if crate::env_registry::env_tri("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL") == Some(true) {
        return true;
    }
    crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|url| !url.is_empty()).is_none_or(|url| {
        reqwest::Url::parse(&url).is_ok_and(|url| url.host_str() == Some("api.anthropic.com") && url.port().is_none())
    })
}

pub(super) fn retired(model: &str) -> bool {
    super::deprecation(model).is_some_and(|dep| dep.remapped_to.is_some() || dep.past)
}

fn suggestion(model: &str, first_party: bool) -> Option<String> {
    let trimmed = model.trim();
    let lower = trimmed.to_lowercase();
    if !first_party || (lower.starts_with("claude-") && lower.len() > "claude-".len() && !lower.contains(char::is_whitespace)) {
        return None;
    }
    let custom = crate::runtime_env::var("ANTHROPIC_CUSTOM_MODEL_OPTION").ok().is_some_and(|option| strip_1m(&option).eq_ignore_ascii_case(strip_1m(trimmed)));
    if custom {
        return None;
    }
    let suggested = shaped(trimmed)?;
    if suggested == lower {
        return None;
    }
    let first = |text: &str| text.chars().next();
    if ALIASES.contains(&suggested.as_str()) && (lower.chars().any(|c| c.is_ascii_digit()) || first(&lower) != first(&suggested) || distance(&lower, &suggested, 1) > 1) {
        return None;
    }
    Some(suggested)
}

fn strip_1m(model: &str) -> &str {
    model.len().checked_sub(4).filter(|at| model.get(*at..).is_some_and(|tail| tail.eq_ignore_ascii_case("[1m]"))).map_or(model, |at| &model[..at])
}

fn shaped(model: &str) -> Option<String> {
    let inner = model.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')).filter(|rest| !rest.is_empty()).unwrap_or(model).trim();
    if let Some(entry) = crate::model_catalog::ENTRIES.iter().find(|entry| entry.display_name.eq_ignore_ascii_case(inner)) {
        return (!retired(entry.id)).then(|| entry.id.to_string());
    }
    if !model.is_empty() && model.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    closest(if model.starts_with('[') { inner } else { model })
}

fn closest(model: &str) -> Option<String> {
    let lower = model.to_lowercase();
    let candidates: Vec<&str> = ALIASES.iter().copied().chain(crate::model_catalog::ENTRIES.iter().map(|entry| entry.id)).collect();
    let prefixed = format!("claude-{lower}");
    let found = if candidates.contains(&prefixed.as_str()) {
        prefixed
    } else {
        let mut near: Vec<(&str, usize)> = Vec::new();
        for candidate in &candidates {
            if near.iter().any(|(seen, _)| seen == candidate) || candidate.chars().count().abs_diff(lower.chars().count()) > 2 {
                continue;
            }
            let edits = distance(&lower, candidate, 2);
            if edits <= 2 {
                near.push((candidate, edits));
            }
        }
        near.sort_by_key(|(_, edits)| *edits);
        near.first()?.0.to_string()
    };
    (ALIASES.contains(&found.as_str()) || !retired(&found)).then_some(found)
}

fn distance(a: &str, b: &str, cap: usize) -> usize {
    if a == b {
        return 0;
    }
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > cap {
        return cap + 1;
    }
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..=b.len() {
        rows[0][j] = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1).min(rows[i][j - 1] + 1).min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()].min(cap + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typo_of_a_known_model_is_named_in_the_notice() {
        assert_eq!(suggestion("sonet", true).as_deref(), Some("sonnet"));
        assert_eq!(suggestion("opus-4-7", true).as_deref(), Some("claude-opus-4-7"));
        assert_eq!(suggestion("Opus 4.7", true).as_deref(), Some("claude-opus-4-7"));
        assert_eq!(suggestion("[claude-opus-4-7]", true).as_deref(), Some("claude-opus-4-7"));
        assert_eq!(suggestion("[sonet]", true), None, "an alias guess must start with the input's first character");
        assert_eq!(suggestion("claude-opsu-4-7", true), None);
        assert_eq!(suggestion("sonet5", true), None);
        assert_eq!(suggestion("4", true), None);
        assert_eq!(suggestion("sonet", false), None);
        let notice = compose("sonet", 1_000_000, Some("sonnet".into()));
        assert_eq!(notice.text, "Claude Code doesn't recognize the model \"sonet\". Did you mean \"sonnet\"?");
    }

    #[test]
    fn without_a_suggestion_the_notice_states_the_assumed_window() {
        let notice = compose("my-gateway-model", 1_000_000, None);
        assert_eq!(
            notice.text,
            "Claude Code doesn't recognize the model \"my-gateway-model\", so it assumes a context window of 1m tokens. Update Claude Code, or see https://code.claude.com/docs/en/model-config#correct-the-window-for-a-gateway-or-custom-model-id to set the window."
        );
        assert_eq!(
            notice.detail,
            "\"my-gateway-model\" isn't described by this version's model catalog; update Claude Code, or map it with behavesAs on a modelPicker row (or modelOverrides, if it is a provider id of a model this version knows). Until then auto-compact keeps this session within 1m tokens (the context window it assumes); if the model accepts less, set CLAUDE_CODE_MAX_CONTEXT_TOKENS to its real window, or set a smaller auto-compact window with /autocompact; CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT=1 restores the previous wait-for-the-API behavior."
        );
        assert!(compose("m", 200_000, None).detail.contains("(the context window it assumes); if the model accepts more, set CLAUDE_CODE_MAX_CONTEXT_TOKENS to its real window; "));
        assert_eq!(window_label(200_000), "200k");
        assert_eq!(window_label(1_500_000), "1.5m");
    }
}
