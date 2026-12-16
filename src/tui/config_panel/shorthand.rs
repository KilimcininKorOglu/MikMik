use super::super::*;

const HELP_WORDS: [&str; 16] = [
    "help", "-h", "--help", "list", "show", "display", "current", "view", "get", "check", "describe", "print", "version",
    "about", "status", "?",
];

const CONSENT_GATED: [&str; 13] = [
    "autoContinueAtUsageLimit",
    "remoteHomeSettings",
    "unattendedServing",
    "orgMemoryWrites",
    "askUserQuestionTimeout",
    "modelProposedGoals",
    "computerUseMode",
    "dialogExpiry",
    "crossSessionInbound",
    "alwaysDeliverInSession",
    "remoteMessageReceipts",
    "apiKey",
    "stopHold",
];

const HELP_LEAD: &str = "Run /config to open settings, or /config key=value to set one directly.";

pub(in crate::tui) fn pairs(args: &str) -> Option<Vec<(String, String)>> {
    let typed = args.trim();
    if !typed.contains('=') {
        return None;
    }
    let words: Vec<&str> = typed.split_whitespace().collect();
    if words.iter().filter(|word| word.contains('=')).count() == 1 {
        let at = typed.find('=')?;
        let key = &typed[..at];
        if key.is_empty() || key.contains(char::is_whitespace) {
            return None;
        }
        return Some(vec![(key.to_string(), typed[at + 1..].to_string())]);
    }
    words
        .iter()
        .map(|word| match word.find('=') {
            Some(at) if at > 0 => Some((word[..at].to_string(), word[at + 1..].to_string())),
            _ => None,
        })
        .collect()
}

fn boolean(raw: &str) -> Option<bool> {
    match raw.trim().to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn shown(text: &str) -> String {
    text.chars().take(4096).filter(|c| !c.is_control()).collect()
}

fn consent_gated(id: &str) -> bool {
    CONSENT_GATED.contains(&id)
        || (id == "chrome" && !matches!(config::growthbook_feature("tengu_joyful_parasol"), Some(Value::Bool(false))))
}

fn lock_writable(id: &str) -> &'static [&'static str] {
    match id {
        "thinking" => &["true", "1", "on", "yes"],
        "remoteControl" => &["false"],
        "unattendedServing" => &[crate::tui::unattended_consent::NOT_ALLOWED],
        _ => &[],
    }
}

fn off_is_panel_only(id: &str) -> bool {
    id == "useAutoModeDuringPlan"
        && !matches!(crate::config::growthbook_feature("bot_protected_tengu_cozy_taco"), Some(serde_json::Value::Bool(false)))
}

#[derive(Debug, PartialEq, Eq)]
enum Typed {
    Panel,
    Help,
    Malformed(String),
    Pairs(Vec<(String, String)>),
}

fn classify(args: &str) -> Typed {
    let typed = args.trim();
    if typed.is_empty() {
        return Typed::Panel;
    }
    if HELP_WORDS.contains(&typed.to_lowercase().as_str()) {
        return Typed::Help;
    }
    match pairs(typed) {
        Some(pairs) => Typed::Pairs(pairs),
        None => Typed::Malformed(format!("Expected key=value, got \"{}\". Run /config to open settings.", shown(typed))),
    }
}

impl App {
    pub(in crate::tui) fn config_shorthand(&mut self, args: &str) -> Option<String> {
        match classify(args) {
            Typed::Panel => None,
            Typed::Help => Some(format!("{HELP_LEAD}\n{}", self.config_key_list())),
            Typed::Malformed(text) => Some(text),
            Typed::Pairs(pairs) => {
                let answers: Vec<String> = pairs.iter().map(|(key, raw)| self.config_pair(key, raw)).collect();
                self.reload_panel_config();
                Some(answers.join("\n"))
            }
        }
    }

    fn config_key_list(&self) -> String {
        let is_default = self.model == crate::agent::default_model();
        crate::localcmd::resolve("config", "help", &self.model, is_default, &self.rt)
            .map(|turn| turn.text.split_once('\n').map_or(String::new(), |(_, list)| list.to_string()))
            .unwrap_or_default()
    }

    fn config_pair(&mut self, key: &str, raw: &str) -> String {
        use panel::RowKind;
        let rows = self.setting_table();
        let folded: Vec<&panel::SettingRow> = rows.iter().filter(|row| row.id.to_lowercase() == key.to_lowercase()).collect();
        let row = rows.iter().find(|row| row.id == key).or(if folded.len() == 1 { Some(folded[0]) } else { None });
        let Some(row) = row else {
            return if folded.len() > 1 {
                let names: Vec<String> = folded.iter().map(|row| shown(&row.id)).collect();
                format!("{} matches {}; type one exactly.", shown(key), names.join(" and "))
            } else {
                format!("{} isn't a /config setting. Run /config to see what's available.", shown(key))
            };
        };
        // `labelBoldSuffix` rows answer by their `searchText`.
        let label = match row.search {
            Some(search) if row.id == "apiKey" => search.to_string(),
            _ => row.label.trim_end().to_string(),
        };
        let id = row.id.to_string();
        if row.disabled && !lock_writable(&id).iter().any(|value| value.eq_ignore_ascii_case(raw)) {
            let reason = if id == "thinking" { crate::thinking::always_on_reason(&self.model) } else { row.desc.clone() };
            return format!("Couldn't save {label}: {}", reason.unwrap_or_default());
        }
        if consent_gated(&id) {
            // A lock that let the value through only ever turns it off.
            let off = (matches!(row.kind, RowKind::Bool(_)) && boolean(raw) == Some(false)) || row.disabled;
            let on = matches!(row.kind, RowKind::Bool(true));
            if off && !on {
                return format!("{key} is already off.");
            }
            if !(off && on) {
                return format!("{label} can't be enabled with key=value \u{2014} open /config to change it from the panel.");
            }
        }
        match &row.kind {
            RowKind::Bool(_) => {
                let Some(value) = boolean(raw) else {
                    return format!("{label} takes true or false, not \"{}\".", shown(raw));
                };
                if !value && off_is_panel_only(&id) {
                    return format!("{label} can't be turned off with key=value. Open /config in a terminal, or set it in your settings file.");
                }
                match self.apply_bool_setting(&id, value) {
                    Ok(()) => format!("Set {label} to {value}"),
                    Err(error) => format!("Couldn't save {label}: {error}"),
                }
            }
            RowKind::Select { ids, labels, .. } => {
                let lower = raw.to_lowercase();
                let found = ids
                    .iter()
                    .position(|option| option.to_lowercase() == lower)
                    .or_else(|| labels.iter().position(|option| option.to_lowercase() == lower));
                let Some(index) = found else {
                    return format!("{label} takes one of: {}.", ids.join(", "));
                };
                let option = ids[index].clone();
                match self.apply_enum_setting(&id, &option) {
                    Ok(()) => format!("Set {label} to {}", shown(&option)),
                    Err(error) => format!("Couldn't save {label}: {error}"),
                }
            }
            RowKind::Link | RowKind::LinkQuiet => self.config_pair_shared(&id, raw, &label),
        }
    }

    fn config_pair_shared(&mut self, id: &str, raw: &str, label: &str) -> String {
        let is_default = self.model == crate::agent::default_model();
        let Some(turn) = crate::localcmd::resolve("config", &format!("{id}={raw}"), &self.model, is_default, &self.rt) else {
            let instead = match id {
                "agentsView" => "/config (Agents view row)",
                "autoUpdatesChannel" => "/channel",
                _ => "/config",
            };
            return format!("{label} can't be set with key=value \u{2014} use {instead}.");
        };
        if let Some(resolved) = turn.model {
            let previous = std::mem::replace(&mut self.model, resolved.clone());
            self.model_display_id = resolved.clone();
            self.model_choice = (raw.trim() != "default").then(|| raw.trim().to_string());
            *self.rt.model.lock().unwrap() = resolved.clone();
            crate::tools::retarget(&mut self.tools, &self.rt, &previous, &resolved);
        }
        turn.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_arguments_answer_instead_of_opening_the_panel() {
        assert_eq!(classify("   "), Typed::Panel);
        for word in ["help", "--HELP", "list", "?", "status"] {
            assert_eq!(classify(word), Typed::Help, "{word}");
        }
        assert_eq!(
            classify("thinking"),
            Typed::Malformed("Expected key=value, got \"thinking\". Run /config to open settings.".into())
        );
        assert_eq!(classify(" thinking=false "), Typed::Pairs(vec![("thinking".into(), "false".into())]));
    }

    #[test]
    fn pairs_follow_the_reference_parser() {
        assert_eq!(pairs("thinking=false"), Some(vec![("thinking".into(), "false".into())]));
        assert_eq!(pairs("language=Brazilian Portuguese"), Some(vec![("language".into(), "Brazilian Portuguese".into())]));
        assert_eq!(pairs("a=1 b=2"), Some(vec![("a".into(), "1".into()), ("b".into(), "2".into())]));
        assert_eq!(pairs("a=1 =2"), None);
        assert_eq!(pairs("a b=1"), None, "a key with a space");
        assert_eq!(pairs("thinking"), None);
        assert_eq!(pairs("=x"), None);
    }

    #[test]
    fn booleans_take_the_reference_spellings() {
        for word in ["1", "TRUE", "yes", " on "] {
            assert_eq!(boolean(word), Some(true), "{word}");
        }
        for word in ["0", "False", "no", "off"] {
            assert_eq!(boolean(word), Some(false), "{word}");
        }
        assert_eq!(boolean("maybe"), None);
    }

    #[test]
    fn chrome_and_dialog_rows_are_consent_gated() {
        assert!(consent_gated("dialogExpiry"));
        assert!(consent_gated("chrome"));
        assert!(!consent_gated("thinking"));
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn locked_rows_keep_only_their_writable_values() {
        assert!(lock_writable("thinking").iter().any(|value| value.eq_ignore_ascii_case("ON")));
        assert!(!lock_writable("thinking").contains(&"false"));
        assert_eq!(lock_writable("remoteControl"), &["false"]);
        assert!(lock_writable("autoCompactWindow").is_empty());
        assert!(off_is_panel_only("useAutoModeDuringPlan"));
        assert!(!off_is_panel_only("thinking"));
    }
}
