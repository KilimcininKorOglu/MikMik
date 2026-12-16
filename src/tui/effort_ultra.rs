use std::time::{Duration, Instant};

use parking_lot::Mutex;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

use super::markdown::Theme;

pub(super) const WORD: &str = "ultracode";
pub(super) const TOGGLE_ON: &str = "Ultracode  on";
const HIGHLIGHT: &str = "#d0b4ff";
const TOGGLE_STEP_MS: u128 = 100;
const TAG_STEP: Duration = Duration::from_millis(120);
const TAG_STEPS: u32 = WORD.len() as u32 + 2;

pub(super) fn still(cwd: &std::path::Path) -> bool {
    static READ: Mutex<Option<(Instant, std::path::PathBuf, bool)>> = Mutex::new(None);
    let now = Instant::now();
    let mut read = READ.lock();
    let reduced = match read.as_ref() {
        Some((at, dir, reduced)) if dir == cwd && now.duration_since(*at) < Duration::from_secs(1) => *reduced,
        _ => {
            let reduced = super::misc_panels::purchase::reduced_motion(cwd);
            *read = Some((now, cwd.to_path_buf(), reduced));
            reduced
        }
    };
    reduced || crate::terminal_setup::screen_reader()
}

fn highlight() -> Color {
    Theme::color_value(HIGHLIGHT).unwrap_or(Color::Reset)
}

pub(super) fn toggle_spans(theme: &Theme, clock_ms: u128, still: bool) -> Vec<Span<'static>> {
    let letters: Vec<char> = TOGGLE_ON.chars().collect();
    let lit = (!still).then(|| (clock_ms / TOGGLE_STEP_MS) as usize % (letters.len() + 4));
    letters
        .iter()
        .enumerate()
        .map(|(index, letter)| {
            let color = if lit == Some(index) { highlight() } else { theme.tokens.effort_ultra };
            Span::styled(letter.to_string(), Style::default().fg(color).add_modifier(Modifier::BOLD))
        })
        .collect()
}

struct Sweep {
    on: bool,
    started: Option<Instant>,
}

static SWEEP: Mutex<Sweep> = Mutex::new(Sweep { on: false, started: None });

fn sweep_letter(sweep: &mut Sweep, on: bool, still: bool, now: Instant) -> Option<i64> {
    let moving = on && !still;
    if moving && !sweep.on {
        sweep.started = Some(now);
    } else if !moving {
        sweep.started = None;
    }
    sweep.on = moving;
    let step = now.duration_since(sweep.started?).as_millis() / TAG_STEP.as_millis();
    if step >= u128::from(TAG_STEPS) {
        sweep.started = None;
        return None;
    }
    Some(step as i64 - 1)
}

fn tag_spans(theme: &Theme, letter: Option<i64>) -> Vec<Span<'static>> {
    let ultra = Style::default().fg(theme.tokens.effort_ultra);
    let Some(lit) = letter else {
        return vec![Span::styled(WORD, ultra)];
    };
    WORD.chars()
        .enumerate()
        .map(|(index, ch)| {
            let index = index as i64;
            let style = if index == lit {
                Style::default().fg(highlight()).add_modifier(Modifier::BOLD)
            } else if index == lit - 1 || index == lit + 1 {
                ultra.add_modifier(Modifier::BOLD)
            } else {
                ultra
            };
            Span::styled(ch.to_string(), style)
        })
        .collect()
}

pub(super) fn prompt_tag(theme: &Theme, on: bool, still: bool) -> Option<(Vec<Span<'static>>, usize)> {
    let letter = sweep_letter(&mut SWEEP.lock(), on, still, Instant::now());
    if letter.is_some() {
        super::frame_clock::live();
    }
    on.then(|| (tag_spans(theme, letter), WORD.len()))
}

pub(super) fn join_tags(
    first: Option<(Vec<Span<'static>>, usize)>,
    second: Option<(Vec<Span<'static>>, usize)>,
) -> Option<(Vec<Span<'static>>, usize)> {
    match (first, second) {
        (Some((mut spans, width)), Some((rest, rest_width))) => {
            spans.push(Span::raw("  "));
            spans.extend(rest);
            Some((spans, width + 2 + rest_width))
        }
        (one, None) | (None, one) => one,
    }
}

pub(super) fn indicator_suffix(on: bool) -> &'static str {
    if on { " \u{b7} ultracode" } else { "" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(spans: &[Span<'static>]) -> String {
        spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn the_toggle_draws_in_effort_ultra_with_one_moving_letter() {
        let theme = Theme::for_name("dark");
        let spans = toggle_spans(&theme, 0, false);
        assert_eq!(text(&spans), "Ultracode  on");
        assert!(spans.iter().all(|span| span.style.add_modifier.contains(Modifier::BOLD)));
        assert_eq!(spans[0].style.fg, Some(highlight()));
        assert!(spans[1..].iter().all(|span| span.style.fg == Some(theme.tokens.effort_ultra)));
        let later = toggle_spans(&theme, 300, false);
        assert_eq!(later[3].style.fg, Some(highlight()));
        assert_eq!(toggle_spans(&theme, 1700, false)[0].style.fg, Some(highlight()));
        assert!(toggle_spans(&theme, 1500, false).iter().all(|span| span.style.fg == Some(theme.tokens.effort_ultra)));
        assert!(toggle_spans(&theme, 300, true).iter().all(|span| span.style.fg == Some(theme.tokens.effort_ultra)));
    }

    #[test]
    fn the_tag_sweeps_once_when_ultracode_turns_on() {
        let theme = Theme::for_name("dark");
        let mut sweep = Sweep { on: false, started: None };
        let start = Instant::now();
        assert_eq!(sweep_letter(&mut sweep, true, false, start), Some(-1));
        assert_eq!(sweep_letter(&mut sweep, true, false, start + Duration::from_millis(250)), Some(1));
        assert_eq!(sweep_letter(&mut sweep, true, false, start + Duration::from_millis(1319)), Some(9));
        assert_eq!(sweep_letter(&mut sweep, true, false, start + Duration::from_millis(1320)), None);
        assert_eq!(sweep_letter(&mut sweep, true, false, start + Duration::from_millis(2000)), None);
        assert_eq!(sweep_letter(&mut sweep, false, false, start), None);
        assert_eq!(sweep_letter(&mut sweep, true, false, start), Some(-1));
        let mut still = Sweep { on: false, started: None };
        assert_eq!(sweep_letter(&mut still, true, true, start), None);

        let lit = tag_spans(&theme, Some(1));
        assert_eq!(text(&lit), "ultracode");
        assert_eq!(lit[1].style.fg, Some(highlight()));
        assert!(lit[0].style.add_modifier.contains(Modifier::BOLD) && lit[2].style.add_modifier.contains(Modifier::BOLD));
        assert!(!lit[3].style.add_modifier.contains(Modifier::BOLD));
        let settled = tag_spans(&theme, None);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].style.fg, Some(theme.tokens.effort_ultra));
    }

    #[test]
    fn tags_join_two_spaces_apart() {
        let joined = join_tags(Some((vec![Span::raw("ultracode")], 9)), Some((vec![Span::raw("\u{21af}")], 1))).unwrap();
        assert_eq!(text(&joined.0), "ultracode  \u{21af}");
        assert_eq!(joined.1, 12);
        assert_eq!(join_tags(None, Some((vec![Span::raw("x")], 1))).unwrap().1, 1);
        assert!(join_tags(None, None).is_none());
        assert_eq!(indicator_suffix(true), " \u{b7} ultracode");
    }
}
