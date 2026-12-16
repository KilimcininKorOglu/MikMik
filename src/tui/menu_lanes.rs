use bun_width::StringWidth;

pub(super) struct Sources {
    enabled: Vec<String>,
    markets: Vec<String>,
    synced: bool,
}

impl Sources {
    pub(super) fn new() -> Self {
        let tiers = crate::managed_settings::all_tiers();
        let enabled = tiers.iter().flat_map(|tier| {
            tier.get("enabledPlugins").and_then(|value| value.as_object())
                .into_iter().flat_map(|entries| entries.iter())
                .filter(|(_, value)| value.as_bool() == Some(true))
                .map(|(name, _)| name.to_lowercase())
        }).collect();
        let markets = tiers.iter().flat_map(|tier| {
            tier.get("extraKnownMarketplaces").and_then(|value| value.as_object())
                .into_iter().flat_map(|entries| entries.keys())
                .map(|name| name.to_lowercase())
        }).collect();
        let synced = crate::config::growthbook_feature("tengu_snappy_lighthouse")
            == Some(serde_json::Value::Bool(true));
        Self { enabled, markets, synced }
    }

    pub(super) fn plugin(&self, repository: Option<&str>) -> Option<&'static str> {
        let repository = repository?;
        let market = repository.rsplit_once('@')?.1;
        if self.enabled.iter().any(|name| name.eq_ignore_ascii_case(repository))
            && (market.eq_ignore_ascii_case("builtin")
                || self.markets.iter().any(|name| name.eq_ignore_ascii_case(market)))
        {
            Some("org")
        } else if market.eq_ignore_ascii_case("synced") && self.synced {
            Some("claude.ai")
        } else {
            None
        }
    }
}

pub(super) fn kind(name: &str, prompt: bool) -> &'static str {
    if prompt { return "skill"; }
    match name.trim_start_matches('/') {
        "advisor" | "agents" | "auto-mode-setup" | "autocompact" | "brief" | "channel" | "chrome" | "clawd" | "cloud-plugins" | "color" | "config" | "effort" | "env" | "experiments" | "extra-usage" | "fast" | "focus" | "goal" | "hooks" | "ide" | "install-github-app" | "install-slack-app" | "issue" | "keybindings" | "mcp" | "memory" | "model" | "output-style" | "passes" | "pause-memory" | "permissions" | "plan" | "plugin" | "project" | "powerup" | "privacy-settings" | "pro-trial-expired" | "rate-limit-options" | "remote-control" | "remote-env" | "use-case" | "sandbox" | "scroll-speed" | "setup-bedrock" | "setup-vertex" | "terminal-setup" | "theme" | "tui" | "upgrade" | "usage-credits" | "vim" | "voice" | "web-setup" | "wellbeing" | "settings-review" => "config",
        "access" | "changelog" | "context" | "diff" | "help" | "input-debug" | "mobile" | "recap" | "release-notes" | "render-debug" | "session" | "skill-doctor" | "skills" | "status" | "usage" | "version" => "info",
        "__remote-workflow" | "workflow-launch-exec" | "autofix-pr" | "autopilot" | "bugfix" | "daemon" | "dashboard" | "docs" | "fork" | "subtask" | "investigate" | "schedule" | "list-agents" | "send-to-project" | "tasks" | "ultraplan" | "ultrareview" | "big-bets" | "workflows" => "agent",
        _ => "action",
    }
}

pub(super) fn lane_text(kind: Option<&str>) -> String {
    match kind {
        None => String::new(),
        Some(kind) => {
            let label = match kind { "action" => "", "info" => "config", other => other };
            format!("{}{}", label, " ".repeat(7usize.saturating_sub(label.width())))
        }
    }
}

pub(super) fn name_width(columns: usize, widest: usize, tag: usize, lanes: usize, description: bool) -> usize {
    let cap = columns * 4 / 10;
    if widest <= cap { return widest; }
    let room = columns as isize - cap as isize - tag as isize - lanes as isize - 4 - isize::from(description);
    cap + if room < 0 { 2 } else { (room as usize).min(2) }
}

pub(super) fn description_width(columns: usize, name: usize, tag: usize, lanes: usize) -> usize {
    columns.saturating_sub(name + tag + lanes + 4)
}

pub(super) fn wrap(text: &str, width: usize) -> (String, Option<String>) {
    if width == 0 || text.width() <= width {
        return (text.to_owned(), None);
    }
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if text[..next].width() > width { break; }
        end = next;
    }
    let head = &text[..end];
    let tail = &text[end..];
    if tail.starts_with(' ') {
        return (head.to_owned(), Some(tail.trim_start_matches(' ').to_owned()));
    }
    if let Some(cut) = head.rfind(' ').filter(|cut| *cut > 0) {
        return (text[..cut].to_owned(), Some(text[cut + 1..].to_owned()));
    }
    (head.to_owned(), Some(tail.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defined_actions_still_reserve_the_lane() {
        assert_eq!(lane_text(None), "");
        assert_eq!(lane_text(Some("action")), "       ");
        assert_eq!(lane_text(Some("skill")), "skill  ");
        assert_eq!(lane_text(Some("agent")), "agent  ");
        assert_eq!(lane_text(Some("info")), "config ");
    }
    #[test]
    fn narrow_columns_account_for_tags_and_lanes() {
        assert_eq!(name_width(80, 50, 0, 7, true), 34);
        assert_eq!(description_width(80, 34, 0, 7), 35);
        assert_eq!(name_width(20, 50, 0, 7, true), 8);
        assert_eq!(description_width(20, 8, 0, 7), 1);
    }
}
