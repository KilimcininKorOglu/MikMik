mod apply;
mod rows;
mod shorthand;

use serde_json::Value;

use super::panel::{Change, ResultLine, RowKind, SettingRow};

pub(super) const GROUPS: [&str; 9] = [
    "Appearance",
    "Model & output",
    "Display",
    "Input & controls",
    "Connections",
    "Plugins",
    "Advanced",
    "Experimental",
    "Internal",
];

pub(super) const MESSAGING: &str = "messaging";

const MOVING: [&str; 5] = ["autoUpdatesChannel", "worktreeBaseRef", "gitignore", "copyFullResponse", "recap"];

const GROUP_ROWS: [(&str, &[&str]); 9] = [
    ("Appearance", &["theme", "language", "reduceMotion"]),
    (
        "Model & output",
        &[
            "model",
            "fast",
            "switchModelsOnFlag",
            "autoContinueAtUsageLimit",
            "outputStyle",
            "defaultView",
            "verbose",
            "autoCompact",
            "autoCompactWindow",
            "idleCompaction",
            "thinking",
            "permissionMode",
            "useAutoModeDuringPlan",
        ],
    ),
    (
        "Display",
        &[
            "autoScroll",
            "progressBar",
            crate::sleep_inhibitor::SETTING,
            "tips",
            "clawdFileProgress",
            "turnDuration",
            "timeFormat",
            "prStatus",
            "externalEditorContext",
        ],
    ),
    (
        "Input & controls",
        &[
            "editor",
            "askUserQuestionTimeout",
            "modelProposedGoals",
            "copyOnSelect",
            "promptSuggestionEnabled",
            "agentsView",
            "defaultToAgentsView",
            "checkpoints",
            "workflows",
            "workflowKeywordTriggerEnabled",
            "artifacts",
        ],
    ),
    (
        "Connections",
        &[
            "notifChannel",
            "inputNeededNotifEnabled",
            "agentPushNotifEnabled",
            "autoConnectIde",
            "autoInstallIdeExtension",
            "diffTool",
            "computerUseMode",
            "chrome",
            "remoteControl",
            "remoteHomeSettings",
            "dialogExpiry",
            MESSAGING,
            "stopHold",
            "crossSessionInbound",
            "alwaysDeliverInSession",
            "remoteMessageReceipts",
            "showExternalIncludesDialog",
            "apiKey",
        ],
    ),
    ("Plugins", &[]),
    ("Advanced", &MOVING),
    ("Experimental", &["precomputeCompactionEnabled", "timestamps", "showStatusInTerminalTab", "teammateMode"]),
    (
        "Internal",
        &["snipEnabled", "snipDebug", "doneMeansMerged", "autoUploadSessions", "autoAddRemoteControlDaemonWorker"],
    ),
];

fn flag(name: &str, fallback: bool) -> bool {
    match crate::config::growthbook_feature(name) {
        Some(Value::Bool(on)) => on,
        _ => fallback,
    }
}

pub(super) fn grouped() -> bool {
    flag("tengu_maple_sundial", false)
}

pub(super) fn sprout() -> bool {
    flag("tengu_compiled_sprout", true)
}

pub(super) fn wording(old: &'static str, new: &'static str) -> &'static str {
    if grouped() {
        new
    } else {
        old
    }
}

fn is_plugin(id: &str) -> bool {
    id.contains('.') || id == "pluginInstructionFiles"
}

pub(super) fn group_of(id: &str) -> &'static str {
    GROUP_ROWS
        .iter()
        .find(|(_, ids)| ids.contains(&id))
        .map(|(group, _)| *group)
        .unwrap_or(if is_plugin(id) { "Plugins" } else { "Advanced" })
}

fn order(id: &str) -> usize {
    for (index, (_, ids)) in GROUP_ROWS.iter().enumerate() {
        if let Some(at) = ids.iter().position(|row| *row == id) {
            return index * 1000 + at;
        }
    }
    let group = if is_plugin(id) { "Plugins" } else { "Advanced" };
    let index = GROUPS.iter().position(|name| *name == group).unwrap_or(0);
    if is_plugin(id) {
        index * 1000
    } else {
        index * 1000 + 999
    }
}

pub(super) fn sort_rows(rows: &mut [SettingRow]) {
    rows.sort_by_key(|row| order(&row.id));
}

pub(super) fn heading_note(group: &str, first: &str) -> Option<&'static str> {
    (group == "Advanced" && MOVING.contains(&first)).then_some("moving to settings.json")
}

pub(super) fn moving_set(id: &str, user: &Value, global: &Value) -> bool {
    match id {
        "autoUpdatesChannel" => user.get("autoUpdatesChannel").is_some(),
        "worktreeBaseRef" => user.pointer("/worktree/baseRef").is_some(),
        "gitignore" => global.get("respectGitignore").and_then(Value::as_bool).is_some_and(|value| !value),
        "copyFullResponse" => global.get("copyFullResponse").and_then(Value::as_bool).is_some_and(|value| value),
        "recap" => user.get("awaySummaryEnabled").is_some(),
        _ => false,
    }
}

pub(super) fn is_messaging(id: &str) -> bool {
    matches!(id, "stopHold" | "crossSessionInbound" | "alwaysDeliverInSession" | "remoteMessageReceipts")
}

pub(super) fn collapse_messaging(rows: Vec<SettingRow>, open: bool) -> Vec<SettingRow> {
    let count = rows.iter().filter(|row| is_messaging(&row.id)).count();
    if open {
        return rows.into_iter().filter(|row| is_messaging(&row.id)).collect();
    }
    if count < 2 {
        return rows;
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut placed = false;
    for row in rows {
        if !is_messaging(&row.id) {
            out.push(row);
        } else if !placed {
            placed = true;
            out.push(SettingRow {
                id: MESSAGING.into(),
                label: "Messaging".into(),
                search: None,
                extra: Vec::new(),
                value: format!("{count} settings"),
                desc: None,
                disabled: false,
                kind: RowKind::Link,
                dialog: None,
            });
        }
    }
    out
}

pub(super) fn sensitive(id: &str) -> bool {
    is_plugin(id)
        || matches!(
            id,
            "autoContinueAtUsageLimit"
                | "remoteHomeSettings"
                | "unattendedServing"
                | "orgMemoryWrites"
                | "askUserQuestionTimeout"
                | "modelProposedGoals"
                | "computerUseMode"
                | "chrome"
                | "dialogExpiry"
                | "stopHold"
                | "crossSessionInbound"
                | "alwaysDeliverInSession"
                | "remoteMessageReceipts"
                | "apiKey"
                | "remoteControl"
                | "fast"
                | "permissionMode"
                | "useAutoModeDuringPlan"
        )
}

pub(super) fn theme_label(id: &str) -> Option<&'static str> {
    Some(match id {
        "auto" => "Auto (match terminal)",
        "dark" => "Dark mode",
        "light" => "Light mode",
        "dark-daltonized" => "Dark mode (colorblind-friendly)",
        "light-daltonized" => "Light mode (colorblind-friendly)",
        "dark-ansi" => "Dark mode (ANSI colors only)",
        "light-ansi" => "Light mode (ANSI colors only)",
        _ => return None,
    })
}

pub(super) const CHANNELS: [&str; 7] =
    ["auto", "iterm2", "terminal_bell", "iterm2_with_bell", "kitty", "ghostty", "notifications_disabled"];

pub(super) fn channel_label(id: &str) -> &str {
    match id {
        "auto" => "Auto",
        "iterm2" => "iTerm2 (OSC 9)",
        "terminal_bell" => "Terminal bell (\\a)",
        "kitty" => "Kitty (OSC 99)",
        "ghostty" => "Ghostty (OSC 777)",
        "iterm2_with_bell" => "iTerm2 with bell",
        "notifications_disabled" => "Disabled",
        other => other,
    }
}

pub(super) fn channel_short(id: &str) -> &str {
    match id {
        "terminal_bell" => "bell",
        "iterm2_with_bell" => "iterm2+bell",
        "notifications_disabled" => "none",
        other => other,
    }
}

pub(super) fn source_name(source: &str) -> &'static str {
    match source {
        "userSettings" => "User settings",
        "projectSettings" => "Shared project settings",
        "localSettings" => "Project local settings",
        "flagSettings" => "Command line arguments",
        "policySettings" => "Enterprise managed settings",
        _ => "Settings",
    }
}

const SOURCES: [&str; 5] = ["userSettings", "projectSettings", "localSettings", "flagSettings", "policySettings"];

pub(super) fn override_notice(key: &str, save_to: &str, path: Option<&str>) -> Option<String> {
    let winner = crate::config::setting_by_source(key)
        .into_iter()
        .rev()
        .find(|(_, value)| path.is_none_or(|path| value.get(path).is_some()))
        .map(|(source, _)| source)?;
    let at = SOURCES.iter().position(|name| *name == save_to)?;
    SOURCES[at + 1..]
        .contains(&winner.as_str())
        .then(|| format!("{} override what you save here", source_name(&winner)))
}

pub(super) fn set_elsewhere(key: &str) -> bool {
    crate::config::setting_by_source(key)
        .last()
        .is_some_and(|(source, _)| source != "userSettings")
}

pub(super) enum UpdaterOff {
    Env(&'static str),
    Config,
}

impl UpdaterOff {
    pub(super) fn text(&self) -> String {
        match self {
            UpdaterOff::Env(var) => format!("set by env: {var}"),
            UpdaterOff::Config => "config".to_string(),
        }
    }
}

pub(super) fn updater_off(global: &Value) -> Option<UpdaterOff> {
    if crate::env_registry::js_truthy("DISABLE_UPDATES") {
        return Some(UpdaterOff::Env("DISABLE_UPDATES"));
    }
    if crate::env_registry::env_bool("DISABLE_AUTOUPDATER") {
        return Some(UpdaterOff::Env("DISABLE_AUTOUPDATER"));
    }
    if crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC") {
        return Some(UpdaterOff::Env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"));
    }
    let native_protected = global.get("installMethod").and_then(Value::as_str) == Some("native")
        && global.get("autoUpdatesProtectedForNative").and_then(Value::as_bool) == Some(true);
    (global.get("autoUpdates").and_then(Value::as_bool) == Some(false) && !native_protected).then_some(UpdaterOff::Config)
}

pub(super) fn push_toggles() -> bool {
    flag("tengu_kairos_push_notifications", false)
        && !crate::config::essential_traffic_only()
        && crate::oauth::load().is_some()
}

pub(super) fn input_needed_push() -> bool {
    flag("tengu_kairos_input_needed_push", false)
}

pub(super) fn enum_picker(id: &str) -> bool {
    is_plugin(id) || matches!(
        id,
        "autoCompactWindow"
            | "timeFormat"
            | "switchModelsOnFlag"
            | "unattendedServing"
            | "crossSessionInbound"
            | "alwaysDeliverInSession"
            | "remoteMessageReceipts"
            | "stopHold"
            | "computerUseMode"
    )
}

pub(super) struct Hints {
    pub search: bool,
    pub query_empty: bool,
    pub tabs: bool,
    pub field: Option<RowKind>,
    pub back: bool,
    pub at_end: bool,
    pub searchable: bool,
    pub width: usize,
}

fn chord(action: &str, context: &str, fallback: &str) -> String {
    crate::keybindings::hint_chord(action, context).unwrap_or_else(|| fallback.to_string())
}

pub(super) fn hint_line(hints: &Hints) -> String {
    use crate::keybindings::chord_hint;
    let mut entries: Vec<(&str, &str, String)> = Vec::new();
    if hints.tabs {
        entries.push(("move", "navigate", chord_hint(&["down"], "navigate", false)));
        let previous = chord("tabs:previous", "Tabs", "left");
        let next = chord("tabs:next", "Tabs", "right");
        entries.push(("switch", "switch", chord_hint(&[&previous, &next], "switch", false)));
        entries.push(("escape", "close", chord_hint(&[&chord("confirm:no", "Settings", "escape")], "close", false)));
    } else if hints.search {
        entries.push(("move", "navigate", chord_hint(&["down"], "navigate", false)));
        entries.push(("move", "switch tabs", chord_hint(&["up"], "switch tabs", false)));
        let verb = if hints.query_empty { "go back" } else { "clear" };
        entries.push(("escape", verb, chord_hint(&["escape"], verb, false)));
    } else {
        let previous = chord("select:previous", "Settings", "up");
        let next = chord("select:next", "Settings", "down");
        let chords = if hints.at_end { vec![previous.as_str()] } else { vec![previous.as_str(), next.as_str()] };
        entries.push(("move", "navigate", chord_hint(&chords, "navigate", false)));
        match &hints.field {
            Some(RowKind::Bool(_)) => entries.push(("toggle", "toggle", chord_hint(&["space"], "toggle", false))),
            Some(RowKind::Select { .. }) => {
                entries.push(("switch", "adjust", chord_hint(&["left", "right"], "adjust", false)));
            }
            Some(RowKind::Link) => entries.push(("enter", "open", chord_hint(&["enter"], "open", false))),
            Some(RowKind::LinkQuiet) => entries.push(("enter", "select", chord_hint(&["enter"], "select", false))),
            None => {}
        }
        if hints.searchable {
            let search = chord("settings:search", "Settings", "/");
            let kind = if search.chars().count() == 1 && search.is_ascii() { "letter" } else { "other" };
            entries.push((kind, "search", chord_hint(&[&search], "search", false)));
        }
        let verb = if hints.back { "go back" } else { "close" };
        entries.push(("escape", verb, chord_hint(&[&chord("confirm:no", "Settings", "escape")], verb, false)));
    }
    finish(entries, hints.width)
}

pub(super) fn picker_hint(width: usize) -> String {
    use crate::keybindings::chord_hint;
    let previous = chord("select:previous", "Select", "up");
    let next = chord("select:next", "Select", "down");
    let entries = vec![
        ("move", "navigate", chord_hint(&[&previous, &next], "navigate", false)),
        ("enter", "select", chord_hint(&["enter"], "select", false)),
        ("escape", "go back", chord_hint(&[&chord("confirm:no", "Confirmation", "escape")], "go back", false)),
    ];
    finish(entries, width)
}

fn finish(mut entries: Vec<(&str, &str, String)>, width: usize) -> String {
    const KINDS: [&str; 7] = ["move", "switch", "toggle", "letter", "enter", "other", "escape"];
    entries.retain(|(_, _, text)| !text.is_empty());
    entries.sort_by_key(|(kind, _, _)| KINDS.iter().position(|known| known == kind).unwrap_or(KINDS.len()));
    let join = |entries: &[(&str, &str, String)]| {
        entries.iter().map(|(_, _, text)| text.as_str()).collect::<Vec<_>>().join(" \u{b7} ")
    };
    let mut line = join(&entries);
    for (kind, verb) in [("move", "navigate"), ("switch", "switch"), ("enter", "select")] {
        if bun_width::width(line.as_str()) <= width {
            break;
        }
        if let Some(at) = entries.iter().position(|(k, v, _)| *k == kind && *v == verb) {
            entries.remove(at);
            line = join(&entries);
        }
    }
    line
}

fn own_report(id: &str) -> bool {
    matches!(id, "apiKey" | "autoCompactWindow")
}

pub(super) fn shown_value(row: &SettingRow, value: &str) -> String {
    if let RowKind::Select { ids, labels, .. } = &row.kind {
        if let Some(at) = ids.iter().position(|id| id == value) {
            return labels[at].clone();
        }
    }
    match value {
        "true" => "on".into(),
        "false" => "off".into(),
        other => other.into(),
    }
}

pub(super) fn raw_value(row: &SettingRow) -> String {
    match &row.kind {
        RowKind::Bool(on) => on.to_string(),
        RowKind::Select { ids, index, .. } => ids.get(*index).cloned().unwrap_or_default(),
        RowKind::Link | RowKind::LinkQuiet => row.value.clone(),
    }
}

pub(super) fn summary(model: Option<&ResultLine>, changes: &[Change], rows: &[SettingRow], own: &[(String, ResultLine)]) -> Vec<ResultLine> {
    let mut out: Vec<ResultLine> = model.into_iter().map(|line| ResultLine { parts: line.parts.clone() }).collect();
    for change in changes {
        let Some(row) = rows.iter().find(|row| row.id == change.id) else { continue };
        if own_report(&row.id) {
            continue;
        }
        let now = raw_value(row);
        if now != change.asked && now == change.before {
            continue;
        }
        let shown = shown_value(row, &now);
        let lead = format!("Set {} to ", row.label);
        let line = ResultLine::new(vec![(lead.as_str(), false), (shown.as_str(), true)]);
        if !out.iter().any(|existing| existing.parts == line.parts) {
            out.push(line);
        }
    }
    out.extend(own.iter().map(|(_, line)| ResultLine { parts: line.parts.clone() }));
    out
}

pub(super) const THINKING_WARNING: &str = "Changing thinking mode mid-conversation slows responses and may lower quality.";

pub(super) const WARNING: &str = "\u{26a0}";

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &'static str) -> SettingRow {
        SettingRow {
            id: id.into(),
            label: id.into(),
            search: None,
            extra: Vec::new(),
            value: "on".into(),
            desc: None,
            disabled: false,
            kind: RowKind::Bool(true),
            dialog: None,
        }
    }

    #[test]
    fn grouped_order_follows_the_category_table() {
        let mut rows: Vec<SettingRow> =
            ["autoCompact", "tips", "plugin.option", "unknownRow", "theme", "gitignore", "model", "teammateMode"]
                .into_iter()
                .map(row)
                .collect();
        sort_rows(&mut rows);
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_ref()).collect();
        assert_eq!(ids, ["theme", "model", "autoCompact", "tips", "plugin.option", "gitignore", "unknownRow", "teammateMode"]);
        assert_eq!(group_of("unknownRow"), "Advanced");
        assert_eq!(heading_note("Advanced", "gitignore"), Some("moving to settings.json"));
        assert_eq!(heading_note("Advanced", "unknownRow"), None);
    }

    #[test]
    fn messaging_rows_fold_into_one_until_opened() {
        let rows = || ["tips", "crossSessionInbound", "dialogExpiry", "remoteMessageReceipts"].into_iter().map(row).collect::<Vec<_>>();
        let folded = collapse_messaging(rows(), false);
        let ids: Vec<&str> = folded.iter().map(|row| row.id.as_ref()).collect();
        assert_eq!(ids, ["tips", MESSAGING, "dialogExpiry"]);
        assert_eq!(folded[1].value, "2 settings");
        let open = collapse_messaging(rows(), true);
        assert_eq!(open.iter().map(|row| row.id.as_ref()).collect::<Vec<_>>(), ["crossSessionInbound", "remoteMessageReceipts"]);
        let one = collapse_messaging(["tips", "crossSessionInbound"].into_iter().map(row).collect(), false);
        assert_eq!(one.len(), 2);
    }

    #[test]
    fn summary_names_rows_by_label_and_drops_reverted_changes() {
        let mut compact = row("autoCompact");
        compact.label = "Auto-compact".into();
        compact.kind = RowKind::Bool(false);
        let mut verbose = row("verbose");
        verbose.label = "Verbose output".into();
        verbose.kind = RowKind::Bool(false);
        let changes = [
            Change { id: "autoCompact".into(), asked: "false".into(), before: "true".into() },
            Change { id: "verbose".into(), asked: "true".into(), before: "false".into() },
            Change { id: "verbose".into(), asked: "false".into(), before: "true".into() },
        ];
        let lines = summary(None, &changes, &[compact, verbose], &[]);
        let text = ResultLine::stdout(&lines);
        assert_eq!(text, "Set Auto-compact to \x1b[1moff\x1b[22m\nSet Verbose output to \x1b[1moff\x1b[22m");
        let reverted = [Change { id: "autoCompact".into(), asked: "true".into(), before: "false".into() }];
        let mut on = row("autoCompact");
        on.kind = RowKind::Bool(false);
        assert!(summary(None, &reverted, &[on], &[]).is_empty());
    }

    #[test]
    fn hint_line_drops_navigation_first_when_narrow() {
        let hints = |width| Hints { search: false, query_empty: true, tabs: false, field: Some(RowKind::Bool(true)), back: false, at_end: false, searchable: true, width };
        assert_eq!(hint_line(&hints(96)), "\u{2191}/\u{2193} to navigate \u{b7} space to toggle \u{b7} / to search \u{b7} esc to close");
        assert_eq!(hint_line(&hints(56)), "space to toggle \u{b7} / to search \u{b7} esc to close");
        let search = Hints { search: true, query_empty: false, tabs: false, field: None, back: false, at_end: false, searchable: true, width: 96 };
        assert_eq!(hint_line(&search), "\u{2193} to navigate \u{b7} \u{2191} to switch tabs \u{b7} esc to clear");
        let link = Hints { field: Some(RowKind::Link), ..hints(96) };
        assert_eq!(hint_line(&link), "\u{2191}/\u{2193} to navigate \u{b7} / to search \u{b7} enter to open \u{b7} esc to close");
        let last = Hints { at_end: true, ..link };
        assert_eq!(hint_line(&last), "\u{2191} to navigate \u{b7} / to search \u{b7} enter to open \u{b7} esc to close");
    }
}
