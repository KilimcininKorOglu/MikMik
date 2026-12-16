use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use tokio::sync::oneshot;
use bun_width::StringWidth;

use super::{guide, head, wrapped};
use crate::tui::dialog_guide::Escape;
use crate::cloud::{self, ConfiguredEnvironment};
use crate::tui::markdown::Theme;

const TITLE: &str = "Select remote environment";
const CONFIGURE: &str = "Configure environments at: https://claude.ai/code";

pub(in crate::tui) enum Outcome {
    Stay,
    Close(Option<String>),
}

struct Listing {
    targets: Vec<Value>,
    pools_from: usize,
    current: Option<(usize, &'static str)>,
    error: Option<String>,
    ignored_pool: Option<(String, &'static str)>,
}

enum State {
    Loading(oneshot::Receiver<Listing>),
    Listed(Listing),
}

pub(in crate::tui) struct RemoteEnv {
    state: State,
    focus: usize,
    cwd: PathBuf,
    reader: crate::tui::option_list::Scroll,
}

fn source_label(source: &str) -> &'static str {
    match source {
        "userSettings" => "user",
        "projectSettings" => "project",
        "localSettings" => "project, gitignored",
        "flagSettings" => "cli flag",
        _ => "managed",
    }
}

fn is_pool(target: &Value) -> bool {
    target.get("kind").and_then(Value::as_str) == Some("self_hosted_pool")
}

fn key_of(target: &Value) -> String {
    cloud::environment_key(target).unwrap_or("").to_string()
}

fn name_of(target: &Value) -> String {
    target.get("name").and_then(Value::as_str).unwrap_or("").to_string()
}

async fn load(cwd: PathBuf) -> Listing {
    let credentials = cloud::claude_ai_token().zip(cloud::organization_uuid());
    let (listed, pools) = match &credentials {
        Some((token, org)) => tokio::join!(cloud::list_environments(token, org, false), cloud::list_self_hosted_pools(token, org, false)),
        None => (Err("Unable to get organization UUID".to_string()), Vec::new()),
    };
    let (environments, error) = match listed {
        Ok(environments) => (environments, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let ConfiguredEnvironment { id, source, ignored_pool } = cloud::configured_environment(&cwd);
    let mut targets: Vec<Value> = environments.into_iter().filter(|env| !is_pool(env)).collect();
    let pools_from = targets.len();
    targets.extend(pools);
    // A pool the settings name is listed even when the service did not.
    if let Some(pool) = id.as_deref().filter(|id| id.starts_with("ccpool_")) {
        if !targets.iter().any(|target| key_of(target) == pool) {
            targets.push(serde_json::json!({
                "kind": "self_hosted_pool", "pool_id": pool, "name": pool, "created_at": "", "alive_runner_count": 0,
            }));
        }
    }
    let current = id
        .as_deref()
        .and_then(|id| targets.iter().position(|target| key_of(target) == id))
        .zip(source);
    Listing { targets, pools_from, current, error, ignored_pool }
}

impl RemoteEnv {
    pub fn new(cwd: PathBuf) -> RemoteEnv {
        let (sender, receiver) = oneshot::channel();
        let task_cwd = cwd.clone();
        tokio::spawn(async move {
            let _ = sender.send(load(task_cwd).await);
        });
        RemoteEnv { state: State::Loading(receiver), focus: 0, cwd, reader: Default::default() }
    }

    pub fn poll(&mut self) {
        let State::Loading(receiver) = &mut self.state else { return };
        let listing = match receiver.try_recv() {
            Ok(listing) => listing,
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(oneshot::error::TryRecvError::Closed) => Listing {
                targets: Vec::new(),
                pools_from: 0,
                current: None,
                error: Some("the listing stopped".into()),
                ignored_pool: None,
            },
        };
        self.focus = listing.current.map(|(index, _)| index).unwrap_or(0);
        self.state = State::Listed(listing);
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        let State::Listed(listing) = &self.state else {
            return if key.code == KeyCode::Esc { Outcome::Close(None) } else { Outcome::Stay };
        };
        let count = listing.targets.len();
        let key = if count > 0 {
            match crate::tui::option_list::read_key(count, &self.reader, &mut self.focus, key) {
                Some(key) => key,
                None => return Outcome::Stay,
            }
        } else {
            key
        };
        match key.code {
            KeyCode::Esc => Outcome::Close(None),
            KeyCode::Up if count > 0 => {
                self.focus = self.focus.saturating_sub(1);
                Outcome::Stay
            }
            KeyCode::Down if count > 0 => {
                self.focus = (self.focus + 1).min(count - 1);
                Outcome::Stay
            }
            KeyCode::Enter if count > 0 => Outcome::Close(Some(self.save(&listing.targets[self.focus]))),
            _ => Outcome::Stay,
        }
    }

    fn save(&self, target: &Value) -> String {
        let key = key_of(target);
        if crate::config::local_settings(&self.cwd).pointer("/remote/defaultEnvironmentId").is_some() {
            crate::config::set_local_path(&self.cwd, &["remote", "defaultEnvironmentId"], None);
        }
        crate::config::set_user_path(&["remote", "defaultEnvironmentId"], Some(Value::String(key.clone())));
        let kind = if is_pool(target) { "self-hosted environment" } else { "remote environment" };
        let resolved = cloud::configured_environment(&self.cwd);
        let note = match (resolved.id, resolved.source) {
            (Some(id), Some(source)) if id != key => {
                format!(" \u{2014} note: {} settings pin {id}, which takes precedence here", source_label(source))
            }
            _ => String::new(),
        };
        format!("Set default {kind} to {} ({key}){note}", name_of(target))
    }

    pub fn lines(&self, width: usize, accent: Color, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let dim = theme.dim_style();
        let mut out = head(width, TITLE, accent);
        let listing = match &self.state {
            State::Loading(_) => {
                out.push(Line::default());
                out.push(Line::from(vec![Span::raw("  "), Span::styled("Loading environments\u{2026}", dim)]));
                out.push(Line::default());
                out.push(guide("Esc to cancel", Escape::Cancel, theme));
                return out;
            }
            State::Listed(listing) => listing,
        };
        let notes = |out: &mut Vec<Line<'static>>, error: bool| {
            if let (true, Some(error)) = (error, &listing.error) {
                out.push(Line::default());
                wrapped(out, "  ", &format!("(couldn't list environments: {error})"), inner, dim);
            }
            if let Some((id, source)) = &listing.ignored_pool {
                out.push(Line::default());
                wrapped(
                    out,
                    "  ",
                    &format!(
                        "(ignoring self-hosted environment default {id} from {} settings \u{2014} self-hosted placement is only honoured from user/policy/flag settings)",
                        source_label(source)
                    ),
                    inner,
                    dim,
                );
            }
        };
        if listing.targets.is_empty() {
            wrapped(&mut out, "  ", CONFIGURE, inner, dim);
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::raw("No remote environments available.")]));
            notes(&mut out, true);
            out.push(Line::default());
            out.push(guide(&crate::keybindings::confirm_guide(), Escape::Cancel, theme));
            return out;
        }
        match listing.current {
            Some((index, source)) => {
                let mut spans = vec![
                    Span::raw("  Currently using: "),
                    Span::styled(name_of(&listing.targets[index]), Style::default().add_modifier(Modifier::BOLD)),
                ];
                if source != "userSettings" {
                    spans.push(Span::raw(format!(" (from {} settings)", source_label(source))));
                }
                out.push(Line::from(spans));
            }
            None => out.push(Line::from("  None of these is your default")),
        }
        out.push(Line::default());
        out.push(Line::from(vec![Span::raw("  "), Span::styled(CONFIGURE, dim)]));
        notes(&mut out, listing.pools_from == 0);
        out.push(Line::default());
        // Name, runner count and id line up in columns three apart; an
        // empty column takes no room.
        let runners = |target: &Value| {
            if is_pool(target) {
                let count = target.get("alive_runner_count").and_then(Value::as_u64).unwrap_or(0);
                format!("{count} {}", if count == 1 { "runner" } else { "runners" })
            } else {
                String::new()
            }
        };
        let name_width = listing.targets.iter().map(|target| name_of(target).width()).max().unwrap_or(0);
        let runner_width = listing.targets.iter().map(|target| runners(target).width()).max().unwrap_or(0);
        let marked = listing.current.is_some();
        let focus_style = Style::default().fg(theme.suggestion);
        if let Some(read) = crate::tui::option_list::read_by_number(|| target_rows(listing, &runners), inner + 2, &self.reader) {
            out.extend(read.into_iter().map(|line| crate::tui::option_list::indent("  ", line)));
            out.push(Line::default());
            out.push(guide("Enter to select \u{b7} Esc to cancel", Escape::Cancel, theme));
            return out;
        }
        for (index, target) in listing.targets.iter().enumerate() {
            if index == listing.pools_from && index > 0 {
                out.push(Line::from(vec![
                    Span::raw("    "),
                    Span::styled("\u{2014} Self-hosted environments \u{2014}", dim),
                ]));
            }
            let focused = index == self.focus;
            let mut spans = vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f} ", focus_style) } else { Span::raw("  ") },
            ];
            if marked {
                if listing.current.is_some_and(|(current, _)| current == index) {
                    spans.push(Span::styled("\u{2714}", Style::default().fg(theme.success).patch(crate::terminal_io::screen_reader::spoken(CURRENT))));
                    spans.push(Span::raw(" "));
                } else {
                    spans.push(Span::raw("  "));
                }
            }
            let name = name_of(target);
            let pad = name_width - name.width();
            spans.push(Span::styled(name, if focused { focus_style } else { Style::default() }));
            let mut meta = String::new();
            if runner_width > 0 {
                let count = runners(target);
                meta.push_str("   ");
                meta.push_str(&count);
                meta.push_str(&" ".repeat(runner_width - count.width()));
            }
            meta.push_str("   ");
            meta.push_str(&key_of(target));
            spans.push(Span::styled(format!("{}{meta}", " ".repeat(pad)), dim));
            out.push(Line::from(spans));
        }
        out.push(Line::default());
        out.push(guide("Enter to select \u{b7} Esc to cancel", Escape::Cancel, theme));
        out
    }
}

const CURRENT: &str = "current:";

fn target_rows(listing: &Listing, runners: &dyn Fn(&Value) -> String) -> Vec<crate::tui::option_list::Row> {
    use crate::tui::option_list::{Item, Row};
    let mut rows = Vec::new();
    for (index, target) in listing.targets.iter().enumerate() {
        if index == listing.pools_from {
            if index > 0 {
                rows.push(Row::Heading(Vec::new()));
            }
            rows.push(Row::Heading(vec![Span::styled("Self-hosted environments", Style::default().add_modifier(Modifier::BOLD))]));
        }
        let current = listing.current.is_some_and(|(current, _)| current == index);
        rows.push(Row::Item(Item {
            icon: current.then(|| "\u{2714}".to_string()),
            icon_style: current.then(|| crate::terminal_io::screen_reader::spoken(CURRENT)),
            label: name_of(target),
            meta: vec![runners(target), key_of(target)],
            description: None,
        }));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_reader_reads_the_environments_by_number() {
        use crate::terminal_io::screen_reader;
        let listing = Listing {
            targets: vec![
                serde_json::json!({"kind": "anthropic_cloud", "environment_id": "env_1", "name": "Default"}),
                serde_json::json!({"kind": "self_hosted_pool", "pool_id": "ccpool_1", "name": "Lab", "alive_runner_count": 2}),
            ],
            pools_from: 1,
            current: Some((0, "userSettings")),
            error: None,
            ignored_pool: None,
        };
        let mut picker = RemoteEnv { state: State::Listed(listing), focus: 0, cwd: PathBuf::from("/"), reader: Default::default() };
        let theme = Theme::for_name("dark");
        let text = |picker: &RemoteEnv| -> Vec<String> {
            picker.lines(80, Color::Reset, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
        };
        screen_reader::tag_labels(true);
        crate::tui::panel::set_screen_reader(Some(true));
        let shown = text(&picker);
        let press = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        assert!(matches!(picker.key(press(KeyCode::Down)), Outcome::Stay));
        picker.key(press(KeyCode::Char('9')));
        picker.key(press(KeyCode::Enter));
        let refused = text(&picker);
        crate::tui::panel::set_screen_reader(None);
        screen_reader::tag_labels(false);
        let at = shown.iter().position(|line| line == "  1. current: Default, env_1").unwrap_or_else(|| panic!("{shown:?}"));
        assert_eq!(
            shown[at..at + 5],
            ["  1. current: Default, env_1", "", "  Self-hosted environments", "  2. Lab, 2 runners \u{b7} ccpool_1", "  Select with numbers [1-2]. Then Enter to submit:"],
        );
        assert_eq!(picker.focus, 0, "arrows move nothing");
        assert!(refused.contains(&"  \"9\" isn't an option. Enter a number between 1 and 2.".to_string()), "{refused:?}");
    }
}
