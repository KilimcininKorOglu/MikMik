//! Pieces of the panels that print mode shows as text.

use std::path::Path;

use bun_width::StringWidth;

use crate::programs::screen;

pub fn auto_mode_setup_blocked(bare: bool) -> Option<&'static str> {
    const NOT_SIGNED_IN: &str = "Auto-mode setup needs a signed-in account to scan your environment, and this session isn\u{2019}t signed in. Run /login, then re-run /auto-mode-setup.";
    const LOGIN_EXPIRED: &str = "Auto-mode setup needs a signed-in account to scan your environment, and this session\u{2019}s login has expired and couldn\u{2019}t be renewed. Run /login to sign in again, then re-run /auto-mode-setup.";
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty());
    if bare || crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_some() || crate::tips::provider() != "firstParty" {
        return None;
    }
    if set("ANTHROPIC_AUTH_TOKEN")
        || set("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR")
        || set("CLAUDE_CODE_OAUTH_TOKEN")
        || crate::config::env_key_approved()
        || crate::config::settings_sources().iter().any(|(_, source)| source.get("apiKeyHelper").is_some_and(|helper| helper.is_string()))
    {
        return None;
    }
    let headers = crate::runtime_env::var("ANTHROPIC_CUSTOM_HEADERS").unwrap_or_default();
    if headers
        .lines()
        .any(|line| line.split_once(':').is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("authorization")))
    {
        return None;
    }
    match crate::oauth::load() {
        Some(stored) if stored.scopes.iter().any(|scope| scope == "user:inference") => {
            let lapsed = stored.expires_at.is_some_and(|at| chrono::Utc::now().timestamp_millis() >= at);
            (lapsed && stored.refresh_token.is_none()).then_some(LOGIN_EXPIRED)
        }
        _ if crate::oauth::refresh_token_blank() => Some(LOGIN_EXPIRED),
        _ => Some(NOT_SIGNED_IN),
    }
}

pub fn wrap_ansi(text: &str, width: usize, trim: bool) -> Vec<String> {
    let mut rows = wrap_with_separators(text, width, trim);
    for row in rows.iter_mut().skip(1) {
        if row.starts_with(' ') {
            row.remove(0);
        }
    }
    if trim {
        for row in &mut rows {
            row.truncate(row.trim_end().len());
        }
    }
    rows
}

pub fn wrap_with_separators(text: &str, width: usize, trim: bool) -> Vec<String> {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut row_width = 0;
    for (index, word) in text.split(' ').enumerate() {
        if index != 0 && (!trim || row_width > 0) {
            if !trim && row_width >= width {
                rows.push(String::new());
                row_width = 0;
            }
            if let Some(row) = rows.last_mut() {
                row.push(' ');
            }
            row_width += 1;
        }
        let word_width = word.width();
        if word_width > width {
            let remaining = width.saturating_sub(row_width);
            let breaks_here = 1 + (word_width - remaining - 1) / width;
            let breaks_next = (word_width - 1) / width;
            if breaks_next < breaks_here {
                rows.push(String::new());
                row_width = 0;
            }
            for grapheme in bun_width::graphemes::graphemes(word) {
                let cells = bun_width::width(grapheme);
                if row_width > 0 && row_width + cells > width {
                    rows.push(String::new());
                    row_width = 0;
                }
                rows.last_mut().unwrap().push_str(grapheme);
                row_width += cells;
            }
            continue;
        }
        if row_width + word_width > width && row_width > 0 && word_width > 0 {
            rows.push(String::new());
            row_width = 0;
        }
        rows.last_mut().unwrap().push_str(word);
        row_width += word_width;
    }
    rows
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Settings,
    Synced,
    Plugin,
}

pub struct SkillStat {
    pub name: String,
    pub source: String,
    pub owner: Owner,
    pub uses: i64,
    pub days: Option<i64>,
    pub listing_tokens: Option<u64>,
}

pub fn skill_stats(cwd: &Path, model: &str) -> Vec<SkillStat> {
    (screen().skill_stats)(cwd, model)
}

pub fn listing_cost(tokens: u64) -> String {
    if tokens < 20 {
        return "< 20".into();
    }
    format!("~{}", compact_count((tokens as f64 / 10.0).round() as u64 * 10))
}

pub fn compact_count(n: u64) -> String {
    let Some((div, unit)) = [(1_000_000_000_000u64, 't'), (1_000_000_000, 'b'), (1_000_000, 'm'), (1_000, 'k')]
        .into_iter()
        .find(|(div, _)| n >= *div)
    else {
        return n.to_string();
    };
    let tenths = (n as u128 * 10 + u128::from(div / 2)) / u128::from(div);
    format!("{}.{}{unit}", tenths / 10, tenths % 10).replacen(".0", "", 1)
}
