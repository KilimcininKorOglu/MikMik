use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalePin {
    pub tier: &'static str,
    pub env_var: &'static str,
    pub pinned_key: &'static str,
    pub default_key: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub tier: &'static str,
    pub env_var: &'static str,
    pub from_key: &'static str,
    pub from_name: &'static str,
    pub to_key: &'static str,
    pub to_name: &'static str,
    pub to_id: String,
}

impl Candidate {
    pub fn upgrade_key(&self) -> String {
        format!("{}-to-{}", self.from_key, self.to_key)
    }
}

const TIERS: [(&str, &[&str]); 3] = [
    ("sonnet", &["ANTHROPIC_DEFAULT_SONNET_MODEL"]),
    ("opus", &["ANTHROPIC_DEFAULT_OPUS_MODEL"]),
    ("haiku", &["ANTHROPIC_SMALL_FAST_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL"]),
];

pub fn tier_label(tier: &str) -> &'static str {
    match tier {
        "sonnet" => "Sonnet",
        "opus" => "Opus",
        "haiku" => "Haiku",
        _ => "Fable",
    }
}

fn catalog_key(model: &str) -> Option<&'static str> {
    crate::model_catalog::by_provider_id(model).map(|entry| entry.key).or_else(|| crate::model_catalog::key_for(model))
}

fn position(key: &str) -> Option<usize> {
    crate::model_catalog::ENTRIES.iter().position(|entry| entry.key == key)
}

pub fn stale_pins(provider: &str, env: impl Fn(&str) -> Option<String>, policy_env: &Value) -> Vec<StalePin> {
    let catalog = crate::model_catalog::catalog_provider(provider);
    let mut pins = Vec::new();
    for (tier, vars) in TIERS {
        let Some(default_key) = crate::model_catalog::alias_default(tier, catalog).and_then(crate::model_catalog::by_id).map(|entry| entry.key) else { continue };
        let mut found = None;
        for var in vars {
            let Some(value) = env(var).filter(|value| !value.is_empty()) else { continue };
            if policy_env.get(*var).is_some() {
                break;
            }
            if provider == "bedrock" && value.contains("application-inference-profile") {
                continue;
            }
            let Some(key) = catalog_key(&value) else { continue };
            if crate::model_catalog::tier_of(key) != Some(tier) || key == default_key {
                continue;
            }
            found = Some((*var, key));
            break;
        }
        let Some((env_var, pinned_key)) = found else { continue };
        if position(pinned_key) >= position(default_key) {
            continue;
        }
        pins.push(StalePin { tier, env_var, pinned_key, default_key });
    }
    pins
}

fn declined_key(provider: &str) -> &'static str {
    if provider == "vertex" { "vertexDeclinedUpgrades" } else { "bedrockDeclinedUpgrades" }
}

pub fn not_declined(provider: &str, candidates: Vec<Candidate>, config: &Value) -> Vec<Candidate> {
    let declined = config.get(declined_key(provider));
    candidates
        .into_iter()
        .filter(|candidate| declined.and_then(|map| map.get(candidate.tier)).and_then(Value::as_str) != Some(candidate.upgrade_key().as_str()))
        .collect()
}

pub fn decline(provider: &str, candidate: &Candidate) {
    let key = declined_key(provider);
    let _ = crate::config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            let entry = object.entry(key).or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            entry[candidate.tier] = json!(candidate.upgrade_key());
        }
        Ok(())
    });
}

pub fn accepted_env(candidate: &Candidate) -> Vec<(&'static str, String)> {
    if candidate.tier == "haiku" {
        let mut env = vec![("ANTHROPIC_DEFAULT_HAIKU_MODEL", candidate.to_id.clone())];
        if candidate.env_var == "ANTHROPIC_SMALL_FAST_MODEL" {
            env.push(("ANTHROPIC_SMALL_FAST_MODEL", candidate.to_id.clone()));
        }
        env
    } else {
        vec![(candidate.env_var, candidate.to_id.clone())]
    }
}

pub fn accept(candidate: &Candidate) -> bool {
    let env = accepted_env(candidate);
    let saved = crate::config::transact_user_settings(|object| {
        let entry = object.entry("env").or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        for (name, value) in &env {
            entry[*name] = json!(value);
        }
        Ok(())
    });
    if saved.is_err() {
        return false;
    }
    for (name, value) in env {
        crate::runtime_env::set_var(name, value);
    }
    true
}

static PENDING: std::sync::Mutex<Option<(&'static str, Vec<Candidate>)>> = std::sync::Mutex::new(None);

pub fn set_pending(provider: &'static str, candidates: Vec<Candidate>) {
    *PENDING.lock().unwrap_or_else(|error| error.into_inner()) = (!candidates.is_empty()).then_some((provider, candidates));
}

pub fn has_pending() -> bool {
    PENDING.lock().unwrap_or_else(|error| error.into_inner()).is_some()
}

pub fn take_dialog() -> Option<Dialog> {
    let (provider, pending) = PENDING.lock().unwrap_or_else(|error| error.into_inner()).take()?;
    Some(Dialog { provider, pending, at: 0, accepted_any: false, phase: Phase::Asking, sel: 0 })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Asking,
    SaveFailed(Instant),
    Relaunching(Instant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    Done,
    Relaunch,
}

pub struct Dialog {
    provider: &'static str,
    pending: Vec<Candidate>,
    at: usize,
    accepted_any: bool,
    phase: Phase,
    sel: usize,
}

const PERMISSION: Color = Color::Rgb(177, 185, 249);

impl Dialog {
    fn next(&mut self, accepted: bool, now: Instant) -> Option<Finish> {
        self.accepted_any |= accepted;
        self.sel = 0;
        if self.at + 1 < self.pending.len() {
            self.at += 1;
            self.phase = Phase::Asking;
            return None;
        }
        if self.accepted_any {
            self.phase = Phase::Relaunching(now);
            return None;
        }
        Some(Finish::Done)
    }

    fn answer(&mut self, yes: bool, now: Instant) -> Option<Finish> {
        let candidate = self.pending[self.at].clone();
        if !yes {
            decline(self.provider, &candidate);
            return self.next(false, now);
        }
        if accept(&candidate) {
            return self.next(true, now);
        }
        self.phase = Phase::SaveFailed(now);
        None
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<Finish> {
        if self.phase != Phase::Asking {
            return None;
        }
        let now = Instant::now();
        match key.code {
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('k') | KeyCode::Char('j') => {
                self.sel = 1 - self.sel;
                None
            }
            KeyCode::Enter => self.answer(self.sel == 0, now),
            KeyCode::Char('y') => self.answer(true, now),
            KeyCode::Char('n') | KeyCode::Esc => self.answer(false, now),
            _ => None,
        }
    }

    pub fn tick(&mut self, now: Instant) -> Option<Finish> {
        match self.phase {
            Phase::SaveFailed(at) if now.duration_since(at) >= Duration::from_secs(2) => self.next(false, now),
            Phase::Relaunching(at) if now.duration_since(at) >= Duration::from_millis(250) => Some(Finish::Relaunch),
            _ => None,
        }
    }

    pub fn lines(&self, width: u16) -> Vec<Line<'static>> {
        let candidate = &self.pending[self.at];
        let tier = tier_label(candidate.tier);
        match self.phase {
            Phase::Relaunching(_) => {
                return vec![Line::from(Span::styled("Restarting Claude Code to apply the new model\u{2026}", Style::default().add_modifier(Modifier::DIM)))];
            }
            Phase::SaveFailed(_) => {
                return vec![Line::from(Span::styled(format!("Couldn't save {tier} upgrade to settings."), Style::default().fg(Color::Rgb(255, 107, 128))))];
            }
            Phase::Asking => {}
        }
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().add_modifier(Modifier::DIM);
        let accent = Style::default().fg(PERMISSION);
        let mut lines = vec![
            Line::from(Span::styled("\u{2500}".repeat(width as usize), accent)),
            Line::from(vec![Span::raw("  "), Span::styled(format!("Newer {tier} model available"), accent.add_modifier(Modifier::BOLD))]),
            Line::from(""),
            Line::from(vec![Span::raw("  "), Span::styled("Currently pinned", bold), Span::raw("  "), Span::raw(candidate.from_name)]),
            Line::from(vec![
                Span::raw("  "),
                Span::styled("Latest available", bold),
                Span::raw("  "),
                Span::raw(candidate.to_name),
                Span::raw(" "),
                Span::styled(candidate.to_id.clone(), dim),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::raw(format!("  Update settings to use {}? ", candidate.to_name)),
                Span::styled("Claude Code will restart to apply.", dim),
            ]),
            Line::from(""),
        ];
        for (index, label) in ["Yes", "No"].into_iter().enumerate() {
            let selected = index == self.sel;
            let style = if selected { Style::default().fg(Color::Rgb(177, 185, 249)) } else { Style::default() };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(if selected { "\u{276f} " } else { "  " }, style),
                Span::styled(format!("{}. {label}", index + 1), style),
            ]));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
    }

    #[test]
    fn a_pin_older_than_the_tier_default_is_stale() {
        let pins = stale_pins("vertex", env(&[("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-7"), ("ANTHROPIC_DEFAULT_SONNET_MODEL", "claude-sonnet-5-5")]), &json!({}));
        assert_eq!(pins, vec![StalePin { tier: "opus", env_var: "ANTHROPIC_DEFAULT_OPUS_MODEL", pinned_key: "opus47", default_key: "opus55" }]);
        assert!(stale_pins("vertex", env(&[("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-7")]), &json!({"ANTHROPIC_DEFAULT_OPUS_MODEL": "claude-opus-4-7"})).is_empty());
        assert!(stale_pins("vertex", env(&[("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-sonnet-4-5")]), &json!({})).is_empty());
        assert!(stale_pins("bedrock", env(&[("ANTHROPIC_DEFAULT_OPUS_MODEL", "arn:aws:bedrock:us-east-1:1:application-inference-profile/x")]), &json!({})).is_empty());
    }

    fn candidate(tier: &'static str, env_var: &'static str) -> Candidate {
        Candidate { tier, env_var, from_key: "haiku35", from_name: "Haiku 3.5", to_key: "haiku45", to_name: "Haiku 4.5", to_id: "claude-haiku-4-5@20251001".into() }
    }

    #[test]
    fn a_declined_upgrade_is_not_offered_again_and_haiku_writes_both_settings() {
        let offer = candidate("haiku", "ANTHROPIC_SMALL_FAST_MODEL");
        assert_eq!(offer.upgrade_key(), "haiku35-to-haiku45");
        assert!(not_declined("vertex", vec![offer.clone()], &json!({"vertexDeclinedUpgrades": {"haiku": "haiku35-to-haiku45"}})).is_empty());
        assert_eq!(not_declined("bedrock", vec![offer.clone()], &json!({"vertexDeclinedUpgrades": {"haiku": "haiku35-to-haiku45"}})).len(), 1);
        assert_eq!(
            accepted_env(&offer),
            vec![("ANTHROPIC_DEFAULT_HAIKU_MODEL", "claude-haiku-4-5@20251001".to_string()), ("ANTHROPIC_SMALL_FAST_MODEL", "claude-haiku-4-5@20251001".to_string())]
        );
    }

    #[test]
    fn the_dialog_names_the_pinned_and_latest_models() {
        let dialog = Dialog { provider: "vertex", pending: vec![candidate("haiku", "ANTHROPIC_DEFAULT_HAIKU_MODEL")], at: 0, accepted_any: false, phase: Phase::Asking, sel: 0 };
        let text: Vec<String> = dialog.lines(20).iter().map(|line| line.spans.iter().map(|span| span.content.to_string()).collect()).collect();
        assert_eq!(text[1], "  Newer Haiku model available");
        assert_eq!(text[3], "  Currently pinned  Haiku 3.5");
        assert_eq!(text[4], "  Latest available  Haiku 4.5 claude-haiku-4-5@20251001");
        assert_eq!(text[6], "  Update settings to use Haiku 4.5? Claude Code will restart to apply.");
        assert_eq!(text[8], "  \u{276f} 1. Yes");
    }
}
