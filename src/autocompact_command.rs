use serde_json::json;

use crate::localcmd::window_size;

pub const MIN_WINDOW: u64 = 100_000;
pub const MAX_STOP: u64 = 1_000_000;

#[derive(Debug, PartialEq, Eq)]
pub enum Size {
    InRange { tokens: u64, suffixed: bool },
    BelowMinimum(u64),
    Unusable,
}

pub fn parse_size(text: &str, bare_thousands: bool) -> Size {
    let text = text.trim();
    let unit = match text.chars().last().map(|ch| ch.to_ascii_lowercase()) {
        Some('m') => Some(1_000_000.0),
        Some('k') => Some(1_000.0),
        _ => None,
    };
    let number = match unit {
        Some(unit) => text[..text.len() - 1].trim().parse::<f64>().map(|value| value * unit),
        None => text.parse::<f64>(),
    };
    let Ok(mut value) = number else { return Size::Unusable };
    if unit.is_none() && bare_thousands && (100.0..=1000.0).contains(&value) {
        value *= 1000.0;
    }
    if !value.is_finite() || value.round() < 1.0 {
        return Size::Unusable;
    }
    let tokens = value.round() as u64;
    if tokens < MIN_WINDOW {
        return Size::BelowMinimum(tokens.min(MIN_WINDOW - 1));
    }
    Size::InRange { tokens, suffixed: unit.is_some() }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Env,
    Settings,
    ModelDefault,
    UnknownModel,
    Auto,
    Experiment,
}

impl Source {
    pub fn chosen(self) -> bool {
        matches!(self, Source::Env | Source::Settings)
    }

    fn reason(self) -> &'static str {
        match self {
            Source::Env => "from CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            Source::UnknownModel => "default for an unrecognized model",
            Source::ModelDefault => "default for this model",
            Source::Settings => "from settings",
            Source::Auto | Source::Experiment => "auto",
        }
    }
}

pub struct Window {
    pub window: u64,
    pub configured: u64,
    pub source: Source,
}

pub fn model_max(model: &str) -> u64 {
    crate::model::info(model).map(|row| row.context_window).unwrap_or(MAX_STOP)
}

fn env_value() -> Option<String> {
    crate::runtime_env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW").ok()
}

fn env_window() -> Option<u64> {
    match parse_size(&env_value()?, false) {
        Size::InRange { tokens, .. } => Some(tokens),
        Size::BelowMinimum(_) => Some(MIN_WINDOW),
        Size::Unusable => None,
    }
}

const LOWERED_WINDOW: u64 = 400_000;
const MIN_LOWERED: u64 = 300_000;
const LOWERED_FLAG: &str = "tengu_glimmering_blanket";

struct Reach {
    flags_on: bool,
    first_party: bool,
    overridden: Option<serde_json::Value>,
    served: Option<serde_json::Value>,
    pct_override: bool,
}

impl Reach {
    fn current() -> Reach {
        let served = crate::config::growthbook_payload(LOWERED_FLAG);
        let overridden = crate::config::growthbook_served(LOWERED_FLAG).filter(|_| served.is_none());
        let pct = crate::env_registry::env_str("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").and_then(|text| text.trim().parse::<f64>().ok());
        Reach {
            flags_on: crate::config::growthbook_enabled(),
            first_party: crate::tips::provider() == "firstParty",
            overridden,
            served,
            pct_override: pct.is_some_and(|pct| pct > 0.0 && pct <= 100.0),
        }
    }
}

fn lowered_window(model: &str, reach: &Reach) -> Option<u64> {
    if reach.pct_override {
        return None;
    }
    let served = match &reach.overridden {
        Some(value) => value,
        None if !reach.flags_on || !reach.first_party => return Some(LOWERED_WINDOW),
        None => reach.served.as_ref()?,
    };
    let windows = served.get("windows")?.as_object()?;
    let entry = windows.get(&crate::model::canonical(model)).or_else(|| windows.get("default"))?;
    let window = entry.as_f64().filter(|value| *value >= MIN_LOWERED as f64 && *value <= MAX_STOP as f64)?.floor() as u64;
    (window < MAX_STOP).then_some(window)
}

pub(crate) fn lowered_default(model: &str) -> Option<Window> {
    let window = model_max(model);
    if crate::model::info(model).is_none() || window < MAX_STOP {
        return None;
    }
    let lowered = lowered_window(model, &Reach::current())?;
    Some(Window { window: window.min(lowered), configured: lowered, source: Source::Experiment })
}

fn default_window(model: &str) -> Window {
    let max = model_max(model);
    // `g=xg()`: with auto-compact off nothing picks a window for the model.
    if !crate::compact::auto_enabled() {
        return Window { window: max, configured: max, source: Source::Auto };
    }
    if let Some(window) = lowered_default(model) {
        return window;
    }
    match crate::model::info(model) {
        None => Window { window: max, configured: max, source: Source::UnknownModel },
        Some(_) if max >= MAX_STOP => Window { window: max, configured: max, source: Source::ModelDefault },
        Some(_) => Window { window: max, configured: max, source: Source::Auto },
    }
}

pub fn resolve(model: &str) -> Window {
    let max = model_max(model);
    if let Some(tokens) = env_window() {
        return Window { window: max.min(tokens), configured: tokens, source: Source::Env };
    }
    if let Some(tokens) = crate::compact::settings_window(model) {
        return Window { window: max.min(tokens), configured: tokens, source: Source::Settings };
    }
    default_window(model)
}

pub fn env_note() -> Option<String> {
    let raw = env_value()?;
    let shown: String = raw
        .chars()
        .take(32)
        .map(|ch| if ch.is_alphanumeric() || "_.,+ $%{}=;-".contains(ch) { ch } else { '?' })
        .collect();
    let quoted = format!("CLAUDE_CODE_AUTO_COMPACT_WINDOW=\"{shown}{}\"", if raw.chars().count() > 32 { "\u{2026}" } else { "" });
    let advice = "Set it to a size of at least 100k, such as 200k or 200000, or unset it.";
    match parse_size(&raw, false) {
        Size::InRange { .. } => None,
        Size::BelowMinimum(tokens) => {
            let noun = if tokens == 1 { "token" } else { "tokens" };
            Some(format!("{quoted} reads as {} {noun}, so Claude Code treats it as the 100k minimum. {advice}", group(tokens)))
        }
        Size::Unusable => Some(format!("{quoted} isn't a usable size, so Claude Code ignores it. {advice}")),
    }
}

fn group(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn label(model: &str) -> String {
    crate::prompt::model_display_name(model)
}

fn capped_note(resolved: &Window) -> String {
    if resolved.configured > resolved.window {
        format!(" \u{b7} capped to {} by model", window_size(resolved.window))
    } else {
        String::new()
    }
}

pub fn current(model: &str) -> String {
    let resolved = resolve(model);
    match resolved.source {
        Source::Auto => "auto".to_string(),
        Source::Experiment => format!("auto ({} tokens){}", window_size(resolved.configured), capped_note(&resolved)),
        source => format!("{} tokens ({}){}", window_size(resolved.configured), source.reason(), capped_note(&resolved)),
    }
}

pub fn text(model: &str) -> String {
    let resolved = resolve(model);
    let mut rows = vec![format!("Auto-compact window for {}: {}", label(model), current(model))];
    if let Some(note) = env_note() {
        rows.push(note);
    }
    if !crate::compact::auto_enabled() {
        rows.push("Auto-compact is off (see /config)".into());
    }
    rows.push("Auto-compact summarizes the conversation as the context nears this size, or your model's maximum context window if that is smaller.".into());
    rows.push("The auto setting picks a window tuned for your model and is strongly recommended for the best cost and performance.".into());
    if resolved.source.chosen() && overrides_default(model, resolved.configured) {
        rows.push("Overriding auto may result in high token usage, especially when resuming long sessions.".into());
    }
    rows.join("\n")
}

pub fn overrides_default(model: &str, window: u64) -> bool {
    model_max(model).min(window) > default_window(model).window
}

pub fn apply(arg: &str, model: &str) -> String {
    if resolve(model).source == Source::Env {
        return "CLAUDE_CODE_AUTO_COMPACT_WINDOW is set and takes precedence. Unset it to change this setting.".into();
    }
    let typed = arg.trim().to_lowercase();
    // The replies to the lowering offer: none is ever pending here.
    if matches!(typed.as_str(), "auto all" | "auto model" | "keep all" | "not now") {
        return if typed == "not now" {
            "No setting changed \u{b7} /autocompact to set a size".into()
        } else {
            "Autocompact unchanged \u{b7} /autocompact to set a size".into()
        };
    }
    let wanted: Option<Option<u64>> = match typed.as_str() {
        "reset" | "unset" | "default" | "auto" => Some(None),
        other => match parse_size(other, true) {
            Size::InRange { tokens, .. } => Some(Some(tokens)),
            _ => None,
        },
    };
    let Some(wanted) = wanted else {
        return format!(
            "Couldn't parse '{}'. Expected 'auto' or at least 100k tokens (e.g. 500k, 200000, or 200 as shorthand)",
            arg.trim()
        );
    };
    let key = crate::model::canonical(model);
    let saved = crate::config::transact_user_settings(|object| {
        let value = match wanted {
            Some(tokens) => json!(tokens),
            None => json!("auto"),
        };
        crate::config::set_path_in(object, &["modelSettings", &key, "autoCompactWindow"], Some(value));
        Ok(())
    });
    if let Err(error) = saved {
        return format!("Couldn't save setting: {error}");
    }
    let resolved = resolve(model);
    let head = format!("Auto-compact window for {}", label(model));
    let applied = (resolved.source == Source::Settings).then_some(resolved.configured);
    let overridden = applied != wanted;
    match wanted {
        None if overridden => format!(
            "{head} set to auto in settings, but a higher-priority override is active ({} tokens)",
            window_size(resolved.window)
        ),
        None => format!("{head} set to auto"),
        Some(tokens) => {
            let tail = if overridden {
                let shown = if resolved.source == Source::ModelDefault && resolved.window == MAX_STOP {
                    "auto".to_string()
                } else {
                    format!("{} tokens", window_size(resolved.window))
                };
                format!(", but a higher-priority override is active ({shown})")
            } else if resolved.window < tokens {
                format!(" (capped to model limit of {})", window_size(resolved.window))
            } else {
                String::new()
            };
            format!("{head} set to {} tokens{tail}", window_size(tokens))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_like_the_reference() {
        assert_eq!(parse_size("500k", false), Size::InRange { tokens: 500_000, suffixed: true });
        assert_eq!(parse_size("200", true), Size::InRange { tokens: 200_000, suffixed: false });
        assert_eq!(parse_size("200", false), Size::BelowMinimum(200));
        assert_eq!(parse_size("1.5m", false), Size::InRange { tokens: 1_500_000, suffixed: true });
        assert_eq!(parse_size("foo", true), Size::Unusable);
    }

    #[test]
    fn the_lowered_window_follows_who_the_flag_can_reach() {
        let reach = |flags_on: bool, first_party: bool, overridden: Option<serde_json::Value>, served: Option<serde_json::Value>| Reach { flags_on, first_party, overridden, served, pct_override: false };
        let model = "claude-opus-5-5";
        assert_eq!(lowered_window(model, &reach(false, true, None, None)), Some(400_000));
        assert_eq!(lowered_window(model, &reach(true, true, None, None)), None);
        assert_eq!(lowered_window(model, &reach(true, true, None, Some(json!({"windows": {"default": 500_000}})))), Some(500_000));
        assert_eq!(lowered_window(model, &reach(true, false, None, Some(json!({"windows": {"default": 500_000}})))), Some(400_000));
        let overridden = json!({"windows": {"default": 600_000, "claude-opus-5-5": 350_000.7}});
        assert_eq!(lowered_window(model, &reach(false, false, Some(overridden.clone()), None)), Some(350_000));
        assert_eq!(lowered_window("claude-sonnet-5-5", &reach(true, true, Some(overridden), None)), Some(600_000));
        assert_eq!(lowered_window(model, &reach(false, true, Some(json!({"windows": {"default": 200_000}})), None)), None);
        assert_eq!(lowered_window(model, &Reach { pct_override: true, ..reach(false, false, None, None) }), None);
    }
}
