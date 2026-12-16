use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::cell::Cell;
use std::path::PathBuf;

use super::cd_command::Moved;
use super::markdown::Theme;
use super::misc_panels::wrap;
use crate::onboarding::trust::{join_list, plural, Facts};

pub(super) struct CdTrust {
    pub(super) target: PathBuf,
    pub(super) typed: String,
    facts: Facts,
    trust_root: Option<PathBuf>,
    sel: usize,
    pub(super) backstop: Option<Moved>,
    cut_off: Cell<bool>,
}

pub(super) enum Answer {
    Stay,
    Decline,
    Accept,
}

const BACKSTOP_BODY: &str = "Its settings declare project permission rules and/or additional directories. They apply only if you trust this directory explicitly (it is trusted through a parent directory so far).";

const TALLER: &str = "To trust this folder, first make the window taller";

pub(super) fn fit_trust(
    height: usize,
    fullscreen: bool,
    cut_off: &Cell<bool>,
    theme: &Theme,
    build: impl Fn(bool, Option<&'static str>) -> Vec<Line<'static>>,
) -> Vec<Line<'static>> {
    let normal = build(false, None);
    if height >= 30 && normal.len() < height {
        cut_off.set(false);
        return normal;
    }
    let short = build(true, None);
    cut_off.set(fullscreen && short.len() >= height);
    if !cut_off.get() {
        return short;
    }
    let warn = Style::default().fg(theme.warning);
    let mut out = vec![Line::from(vec![Span::styled("\u{26A0} ", warn), Span::styled(format!("{TALLER} \u{b7} Esc to cancel"), warn)])];
    out.extend(build(true, Some(TALLER)));
    out
}

impl CdTrust {
    pub(super) fn new(target: PathBuf, typed: String) -> CdTrust {
        let facts = Facts::gather(&target);
        let trust_root = crate::config::repo_root(&target).filter(|root| *root != target);
        CdTrust { target, typed, facts, trust_root, sel: 0, backstop: None, cut_off: Cell::new(false) }
    }

    pub(super) fn backstop(moved: Moved) -> CdTrust {
        let mut dialog = CdTrust::new(moved.dir.clone(), moved.typed.clone());
        dialog.backstop = Some(moved);
        dialog
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Answer {
        match key.code {
            KeyCode::Esc => Answer::Decline,
            KeyCode::Enter if self.sel == 1 && self.cut_off.get() => Answer::Stay,
            KeyCode::Enter => {
                if self.sel == 1 { Answer::Accept } else { Answer::Decline }
            }
            KeyCode::Up if self.sel == 0 && self.backstop.is_some() => Answer::Stay,
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab => {
                self.sel = 1 - self.sel;
                Answer::Stay
            }
            _ => Answer::Stay,
        }
    }

    pub(super) fn lines(&self, width: usize, height: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        fit_trust(height, fullscreen, &self.cut_off, theme, |compact, hint| self.build(width, theme, compact, hint))
    }

    fn build(&self, width: usize, theme: &Theme, compact: bool, hint: Option<&str>) -> Vec<Line<'static>> {
        let warn = Style::default().fg(theme.warning);
        let bold = warn.add_modifier(Modifier::BOLD);
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let cap = width.saturating_sub(2).max(1);
        let backstop = self.backstop.is_some();
        let rows = |text: &str, style: Style| -> Vec<Line<'static>> {
            wrap(text, cap).into_iter().map(|row| Line::from(vec![Span::raw(" "), Span::styled(row, style)])).collect()
        };
        let gap = |out: &mut Vec<Line<'static>>| {
            if !compact {
                out.push(Line::default());
            }
        };
        let title = if backstop { " Now in a new directory:" } else { " Moving to a new directory:" };
        let mut out = vec![Line::from(Span::styled("\u{2500}".repeat(width), warn)), Line::from(Span::styled(title, bold))];
        gap(&mut out);
        out.push(Line::from(Span::styled(format!(" {}", self.target.display()), Style::default().add_modifier(Modifier::BOLD))));
        gap(&mut out);
        if let Some(root) = &self.trust_root {
            let text = format!(
                "This directory is part of the repository at {}. Trusting it trusts that whole repository, including its other worktrees and subdirectories.",
                root.display()
            );
            out.extend(rows(&text, Style::default()));
            gap(&mut out);
        }
        if backstop {
            out.extend(rows(BACKSTOP_BODY, Style::default()));
        } else {
            out.extend(rows("This session hasn't worked here before. Is this a directory you created or one you trust?", Style::default()));
            out.extend(rows("Claude Code'll be able to read, edit, and execute files here.", Style::default()));
        }
        gap(&mut out);
        out.extend(self.disclosures(&rows, warn, bold, dim));
        if !backstop && !self.facts.files.is_empty() {
            out.extend(rows(&format!("Trusting it loads {}.", join_list(&self.facts.files, None)), Style::default()));
        }
        out.push(Line::from(vec![Span::raw(" "), Span::styled("Security guide", dim)]));
        gap(&mut out);
        let labels = if backstop { ["No, keep them off", "Yes, trust it and apply them"] } else { ["No, stay put", "Yes, move here"] };
        for (index, label) in labels.iter().enumerate() {
            if index == self.sel {
                out.push(Line::from(Span::styled(format!(" \u{276f} {label}"), accent)));
            } else {
                out.push(Line::from(format!("   {label}")));
            }
        }
        gap(&mut out);
        out.push(match hint {
            Some(hint) => Line::from(vec![Span::raw(" "), Span::raw(hint.to_string())]),
            None => Line::from(vec![Span::raw(" "), Span::styled("Enter to confirm \u{b7} Esc to cancel", dim)]),
        });
        out
    }

    fn disclosures(
        &self,
        rows: &dyn Fn(&str, Style) -> Vec<Line<'static>>,
        warn: Style,
        bold: Style,
        dim: Style,
    ) -> Vec<Line<'static>> {
        let facts = &self.facts;
        let backstop = self.backstop.is_some();
        let grants = !facts.allow.sources.is_empty() || !facts.dirs.sources.is_empty();
        let others = !backstop && (!facts.hooks.is_empty() || !facts.helpers.is_empty());
        if !grants && !others {
            return Vec::new();
        }
        let _ = warn;
        let mut out = Vec::new();
        let warning = |text: String| -> Vec<Line<'static>> {
            let mut lines = rows(&format!("\u{26A0} {text}"), bold);
            if let Some(first) = lines.first_mut() {
                if let Some(span) = first.spans.get_mut(1) {
                    let rest = span.content.strip_prefix("\u{26A0} ").unwrap_or(&span.content).to_string();
                    *first = Line::from(vec![
                        Span::raw(" "),
                        Span::styled("\u{26A0}", bold),
                        Span::raw(" "),
                        Span::styled(rest, bold),
                    ]);
                }
            }
            lines
        };
        if !facts.allow.sources.is_empty() {
            let list = if facts.allow.rules.is_empty() { String::new() } else { join_list(&facts.allow.rules, Some(8)) };
            out.extend(warning(format!(
                "This directory pre-approves {} {} in {}: {list}",
                facts.allow.raw_count,
                plural(facts.allow.raw_count, "tool permission", "tool permissions"),
                join_list(&facts.allow.sources, None)
            )));
        }
        if !facts.dirs.sources.is_empty() {
            let list = if facts.dirs.dirs.is_empty() { String::new() } else { join_list(&facts.dirs.dirs, Some(6)) };
            out.extend(warning(format!(
                "This directory grants access to {} additional {} in {}: {list}",
                facts.dirs.raw_count,
                plural(facts.dirs.raw_count, "directory", "directories"),
                join_list(&facts.dirs.sources, None)
            )));
        }
        if !backstop && !facts.hooks.is_empty() {
            out.extend(warning(format!(
                "This directory configures hooks that run commands, declared in {}",
                join_list(&facts.hooks, None)
            )));
        }
        if !backstop && !facts.helpers.is_empty() {
            out.extend(warning(format!(
                "This directory runs commands on the session's behalf (auth / header helpers), declared in {}",
                join_list(&facts.helpers, None)
            )));
        }
        out.extend(rows(
            if backstop {
                "These apply to this session only if you trust it. Only proceed if you trust this configuration."
            } else {
                "These will apply to this session as soon as you move. Only proceed if you trust this configuration."
            },
            dim,
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    #[test]
    fn a_cut_off_fullscreen_trust_question_asks_for_a_taller_window() {
        let dir = std::env::temp_dir().join(format!("cd-trust-{}", std::process::id()));
        let mut dialog = CdTrust::new(dir, "elsewhere".into());
        let theme = Theme::default();
        let tall = text(&dialog.lines(80, 40, true, &theme));
        assert!(tall.contains(&String::new()), "the spaced layout keeps its gaps");
        let short = text(&dialog.lines(80, 20, false, &theme));
        assert!(!short.contains(&String::new()), "a short screen drops the gaps");
        assert_eq!(short.last().unwrap(), " Enter to confirm \u{b7} Esc to cancel");
        let cut = text(&dialog.lines(80, 8, true, &theme));
        assert_eq!(cut[0], "\u{26A0} To trust this folder, first make the window taller \u{b7} Esc to cancel");
        assert_eq!(cut.last().unwrap(), " To trust this folder, first make the window taller");
        dialog.sel = 1;
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(dialog.key(enter), Answer::Stay), "a cut-off question cannot be confirmed");
        assert!(matches!(dialog.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), Answer::Decline));
        let classic = text(&dialog.lines(80, 8, false, &theme));
        assert_ne!(classic[0], cut[0], "outside fullscreen the question just scrolls");
        assert!(matches!(dialog.key(enter), Answer::Accept));
    }
}
