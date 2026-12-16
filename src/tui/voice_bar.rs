use std::cell::Cell;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Style};
use ratatui::text::Span;
use serde_json::Value;

use crate::voice::{word_count, VoiceAction, VoiceController, VoiceKey, VoiceMode, VoiceSession, VoiceSettings, VoiceState};

use super::markdown::Theme;
use super::notifications::{Notification, Priority, Tone};
use super::{frame_clock, App, InputState};

const SETTINGS_EVERY: Duration = Duration::from_secs(1);
const FRAME: Duration = Duration::from_millis(50);
const HINT_SESSIONS: u64 = 3;
const LEVEL_GLYPHS: [char; 9] = [' ', '\u{2581}', '\u{2582}', '\u{2583}', '\u{2584}', '\u{2585}', '\u{2586}', '\u{2587}', '\u{2588}'];
const GAIN: f32 = 1.8;
const SMOOTHING: f32 = 0.7;
const QUIET: f32 = 0.15;

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn ms(at: Instant) -> u64 {
    at.saturating_duration_since(*EPOCH).as_millis() as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Anchor {
    before: usize,
    after: usize,
}

#[derive(Default)]
pub(super) struct Voice {
    controller: VoiceController,
    session: Option<VoiceSession>,
    anchor: Option<Anchor>,
    written: String,
    edited: bool,
    kept: Option<String>,
    key_char: Option<char>,
    settings_read: Option<Instant>,
    processing_since: Option<Instant>,
    recording_since: Option<Instant>,
    hint_allowed: Option<bool>,
    hint_counted: bool,
    smoothed: Cell<(f32, u64)>,
}

impl App {
    pub(super) async fn voice_key(&mut self, key: KeyEvent) -> bool {
        if !self.voice.controller.settings.enabled {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let kind = if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || (key.code == KeyCode::Char('c') && ctrl && !shift) {
            VoiceKey::Cancel
        } else if self.prompt_key_action(&key).as_deref() == Some("voice:pushToTalk") {
            VoiceKey::Talk
        } else {
            VoiceKey::Other
        };
        let bare = match key.code {
            KeyCode::Char(ch) if key.modifiers.is_empty() => {
                if kind == VoiceKey::Talk {
                    self.voice.key_char = Some(ch);
                }
                true
            }
            _ => false,
        };
        let length = self.input.text.chars().count();
        let at_end = self.input.cursor == length;
        let resumable = self.voice.kept.as_deref() == Some(self.input.text.as_str()) && at_end;
        let empty = self.input.text.is_empty() || resumable;
        let (taken, actions) = self.voice.controller.key(ms(Instant::now()), kind, bare, empty, at_end);
        let changed = taken || !actions.is_empty();
        self.voice_apply(actions).await;
        if changed {
            frame_clock::changed();
        }
        taken
    }

    pub(super) async fn voice_poll(&mut self) {
        let now = Instant::now();
        let at = ms(now);
        let mut actions = Vec::new();
        if self.voice.settings_read.is_none_or(|read| now.duration_since(read) >= SETTINGS_EVERY) {
            self.voice.settings_read = Some(now);
            let mut settings = VoiceSettings::merged();
            settings.enabled = settings.enabled && crate::commands::voice_command_enabled();
            if settings != self.voice.controller.settings {
                actions.extend(self.voice.controller.set_settings(settings));
                frame_clock::changed();
            }
            self.count_footer_hint();
        }
        let Voice { controller, session, .. } = &mut self.voice;
        if let Some(session) = session.as_mut() {
            while let Ok(event) = session.events.try_recv() {
                actions.extend(controller.event(at, event));
                frame_clock::changed();
            }
        }
        if self.voice.anchor.is_some() && !self.voice.edited && self.input.text != self.voice.written {
            self.voice.edited = true;
            actions.extend(self.voice.controller.prompt_changed(self.input.text.is_empty()));
        }
        if self.voice.kept.as_ref().is_some_and(|kept| *kept != self.input.text) {
            self.voice.kept = None;
        }
        if self.voice.controller.state() == VoiceState::Recording && self.dialog_active() {
            actions.extend(self.voice.controller.prompt_out_of_reach(false));
        }
        actions.extend(self.voice.controller.tick(at, self.input.text.is_empty()));
        if !actions.is_empty() {
            frame_clock::changed();
        }
        self.voice_apply(actions).await;
        if let Some(due) = self.voice.controller.next_due() {
            frame_clock::pass_at(*EPOCH + Duration::from_millis(due));
        }
    }

    async fn voice_apply(&mut self, actions: Vec<VoiceAction>) {
        for action in actions {
            match action {
                VoiceAction::Anchor { strip } => {
                    let key = self.voice.key_char.unwrap_or(' ');
                    anchor(&mut self.input, &mut self.voice, strip as usize, key);
                }
                VoiceAction::ResetAnchor => reset_anchor(&mut self.input, &mut self.voice),
                VoiceAction::Start => {
                    let language = crate::config::merged_setting("language");
                    let language = language.as_ref().and_then(Value::as_str).map(str::to_string);
                    self.voice.session = Some(VoiceSession::start(self.cwd.clone(), language, frame_clock::wake));
                    self.voice.recording_since = Some(Instant::now());
                    self.voice.smoothed.set((0.0, 0));
                }
                VoiceAction::Finish => {
                    if let Some(session) = &self.voice.session {
                        session.finish();
                    }
                    self.voice.processing_since = Some(Instant::now());
                }
                VoiceAction::Cancel => self.voice.session = None,
                VoiceAction::Reconnect => {
                    if let Some(session) = &self.voice.session {
                        session.reconnect();
                    }
                }
                VoiceAction::Interim(words) => {
                    write(&mut self.input, &mut self.voice, &words);
                }
                VoiceAction::Transcript { text, kept } => self.voice_transcript(&text, kept).await,
                VoiceAction::Submit => {
                    let key = self.voice.key_char.unwrap_or(' ');
                    let length = self.input.text.chars().count();
                    if self.input.text.ends_with(key) || (key == ' ' && self.input.text.ends_with('\u{3000}')) {
                        self.input.replace(length - 1, length, "");
                    }
                    self.submit_typed().await;
                }
                VoiceAction::Notice(notice) => {
                    let enter = crate::keybindings::shortcut("chat:submit", "Chat", "Enter");
                    let text = if self.voice.kept.as_deref() == Some(self.input.text.as_str()) {
                        let send = if enter.is_empty() { String::new() } else { format!(", {enter} to send") };
                        format!("text kept{send} \u{b7} {notice}")
                    } else {
                        notice.to_string()
                    };
                    let note = Notification::text("voice-auto-stop", text, Some(Tone::Warning), Priority::Immediate).timeout(Duration::from_secs(10));
                    self.notifications.add(note, Instant::now());
                }
                VoiceAction::Error(text) => {
                    let note = Notification::text("voice-error", text, Some(Tone::Error), Priority::Immediate).timeout(Duration::from_secs(10));
                    self.notifications.add(note, Instant::now());
                }
            }
        }
        if self.voice.controller.state() == VoiceState::Idle {
            self.voice.anchor = None;
            self.voice.session = None;
            self.voice.processing_since = None;
            self.voice.recording_since = None;
        }
    }

    async fn voice_transcript(&mut self, text: &str, kept: bool) {
        let key = self.voice.key_char.unwrap_or(' ');
        let Some(extra) = insert_transcript(&mut self.input, &mut self.voice, text, kept, key) else { return };
        let settings = self.voice.controller.settings.clone();
        if settings.mode != VoiceMode::Tap && extra > 0 {
            return;
        }
        let send = !kept && !self.shell.is_bash() && (settings.mode == VoiceMode::Tap || settings.auto_submit) && word_count(text) >= 3;
        if send {
            self.submit_typed().await;
        }
        self.voice.controller.awaiting_double_tap = settings.mode != VoiceMode::Tap && !send;
    }

    fn count_footer_hint(&mut self) {
        if self.voice.hint_counted || !self.voice.controller.settings.enabled {
            return;
        }
        let global = crate::config::read_global_root();
        let seen = global.get("voiceFooterHintSeenCount").and_then(Value::as_u64).unwrap_or(0);
        let allowed = *self.voice.hint_allowed.get_or_insert(seen < HINT_SESSIONS);
        if allowed {
            crate::config::set_global_path(&["voiceFooterHintSeenCount"], Some(Value::from(seen + 1)));
        }
        self.voice.hint_counted = true;
    }

    pub(super) fn voice_footer_hint(&self) -> Option<String> {
        let voice = &self.voice;
        if !voice.controller.settings.enabled || voice.controller.state() != VoiceState::Idle || voice.controller.warming_up() || voice.hint_allowed != Some(true) {
            return None;
        }
        let key = crate::keybindings::shortcut("voice:pushToTalk", "Chat", "space");
        (!key.is_empty()).then(|| format!("hold {key} to speak"))
    }

    pub(super) fn voice_status(&self) -> Option<Vec<Span<'static>>> {
        let voice = &self.voice;
        if !voice.controller.settings.enabled {
            return None;
        }
        let reduced = super::misc_panels::purchase::reduced_motion(&self.cwd);
        let since = voice.processing_since.map(|at| at.elapsed());
        let spans = status_spans(voice.controller.state(), voice.controller.warming_up(), voice.controller.settings.mode, since, reduced, &self.theme)?;
        if since.is_some() && !reduced {
            frame_clock::redraw_at(Instant::now() + FRAME);
        }
        Some(spans)
    }

    pub(super) fn voice_cursor(&self) -> Option<(char, Color)> {
        let level = self.voice.controller.level()?;
        let since = self.voice.recording_since?;
        let frame = since.elapsed().as_millis() as u64;
        frame_clock::redraw_at(Instant::now() + FRAME);
        let (smoothed, at) = self.voice.smoothed.get();
        let smoothed = if frame > at { smooth(smoothed, level) } else { smoothed };
        self.voice.smoothed.set((smoothed, frame.max(at)));
        Some(meter(smoothed, level, frame))
    }
}

fn anchor(input: &mut InputState, voice: &mut Voice, strip: usize, key: char) {
    let chars: Vec<char> = input.text.chars().collect();
    let cursor = input.cursor.min(chars.len());
    let run = chars[..cursor].iter().rev().take_while(|c| **c == key || (key == ' ' && **c == '\u{3000}')).count();
    let start = cursor - run.min(strip);
    let after = chars.len() - cursor;
    input.replace(start, cursor, "");
    if chars.get(cursor).is_some_and(|c| !c.is_whitespace()) {
        input.replace(start, start, " ");
        input.cursor = start;
    }
    voice.anchor = Some(Anchor { before: start, after });
    voice.written = input.text.clone();
    voice.edited = false;
}

fn reset_anchor(input: &mut InputState, voice: &mut Voice) {
    let Some(anchor) = voice.anchor.take() else { return };
    if input.text != voice.written {
        return;
    }
    let length = input.text.chars().count();
    input.replace(anchor.before, length.saturating_sub(anchor.after).max(anchor.before), "");
    input.cursor = anchor.before;
}

fn region(input: &InputState, anchor: Anchor, end: usize, words: &str) -> (String, usize) {
    let chars: Vec<char> = input.text.chars().collect();
    let lead = anchor.before > 0 && !chars[anchor.before - 1].is_whitespace() && !words.is_empty();
    let trail = chars.get(end).is_some_and(|c| !c.is_whitespace());
    let text = format!("{}{words}{}", if lead { " " } else { "" }, if trail { " " } else { "" });
    (text, anchor.before + usize::from(lead) + words.chars().count())
}

fn write(input: &mut InputState, voice: &mut Voice, words: &str) {
    let Some(anchor) = voice.anchor else { return };
    if input.text != voice.written {
        return;
    }
    let end = input.text.chars().count().saturating_sub(anchor.after).max(anchor.before);
    let (text, cursor) = region(input, anchor, end, words);
    input.replace(anchor.before, end, &text);
    input.cursor = cursor;
    voice.written = input.text.clone();
}

fn insert_transcript(input: &mut InputState, voice: &mut Voice, text: &str, kept: bool, key: char) -> Option<usize> {
    let anchor = voice.anchor?;
    let written = voice.written.clone();
    let extra = input.text.strip_prefix(written.as_str()).filter(|_| anchor.after == 0).unwrap_or("");
    let only_keys = extra.chars().all(|c| c == key || (key == ' ' && c == '\u{3000}'));
    if input.text != written && !(only_keys && !extra.is_empty()) {
        return None;
    }
    let extra = extra.chars().count();
    let end = written.chars().count().saturating_sub(anchor.after).max(anchor.before);
    let (inserted, cursor) = region(input, anchor, end, text);
    input.replace(anchor.before, end, &inserted);
    input.cursor = cursor + extra;
    voice.anchor = Some(Anchor { before: cursor, after: anchor.after });
    voice.written = input.text.clone();
    voice.kept = kept.then(|| input.text.clone());
    Some(extra)
}

fn status_spans(state: VoiceState, warming: bool, mode: VoiceMode, processing: Option<Duration>, reduced: bool, theme: &Theme) -> Option<Vec<Span<'static>>> {
    let dim = theme.dim_style();
    Some(match state {
        VoiceState::Idle if warming => vec![Span::styled("keep holding\u{2026}", dim)],
        VoiceState::Idle => return None,
        VoiceState::Recording if mode == VoiceMode::Tap => {
            let dot = if crate::platform::platform() == crate::platform::Platform::Macos { '\u{23FA}' } else { '\u{25CF}' };
            vec![Span::styled(format!("{dot} REC"), Style::default().fg(theme.error)), Span::styled(" \u{b7} tap to send", dim)]
        }
        VoiceState::Recording => vec![Span::styled("listening\u{2026}", dim)],
        VoiceState::Processing => {
            let color = if reduced {
                theme.warning
            } else {
                let seconds = processing.unwrap_or_default().as_secs_f64();
                let swing = ((seconds * std::f64::consts::PI * 2.0 / 2.0).sin() + 1.0) / 2.0;
                let grey = |from: f64, to: f64| (from + (to - from) * swing).round() as u8;
                Color::Rgb(grey(153.0, 185.0), grey(153.0, 185.0), grey(153.0, 185.0))
            };
            vec![Span::styled("Transcribing\u{2026}", Style::default().fg(color))]
        }
    })
}

fn smooth(smoothed: f32, level: f32) -> f32 {
    smoothed * SMOOTHING + (level * GAIN).min(1.0) * (1.0 - SMOOTHING)
}

fn meter(smoothed: f32, level: f32, frame: u64) -> (char, Color) {
    let top = (LEVEL_GLYPHS.len() - 1) as f32;
    let index = (smoothed * top).round().clamp(1.0, top) as usize;
    let color = if level < QUIET {
        Color::Rgb(128, 128, 128)
    } else {
        let (r, g, b) = hue_rgb((frame as f64 / 1000.0 * 90.0) % 360.0);
        Color::Rgb(r, g, b)
    };
    (LEVEL_GLYPHS[index], color)
}

fn hue_rgb(hue: f64) -> (u8, u8, u8) {
    let hue = (hue % 360.0 + 360.0) % 360.0;
    let chroma = (1.0 - (2.0 * 0.6 - 1.0f64).abs()) * 0.7;
    let x = chroma * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let m = 0.6 - chroma / 2.0;
    let (r, g, b) = match hue {
        h if h < 60.0 => (chroma, x, 0.0),
        h if h < 120.0 => (x, chroma, 0.0),
        h if h < 180.0 => (0.0, chroma, x),
        h if h < 240.0 => (0.0, x, chroma),
        h if h < 300.0 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let channel = |value: f64| ((value + m) * 255.0).round() as u8;
    (channel(r), channel(g), channel(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(text: &str, cursor: usize) -> InputState {
        let mut input = InputState::new();
        input.set(text.to_string());
        input.cursor = cursor;
        input
    }

    #[test]
    fn dictation_goes_in_at_the_place_with_spaces_around_it() {
        let mut voice = Voice::default();
        let mut composer = input("fix  the bug", 5);
        anchor(&mut composer, &mut voice, 2, ' ');
        assert_eq!((composer.text.as_str(), composer.cursor), ("fix the bug", 3));
        write(&mut composer, &mut voice, "really");
        assert_eq!((composer.text.as_str(), composer.cursor), ("fix really the bug", 10));
        write(&mut composer, &mut voice, "");
        assert_eq!(composer.text, "fix the bug");
        assert_eq!(insert_transcript(&mut composer, &mut voice, "quickly", false, ' '), Some(0));
        assert_eq!((composer.text.as_str(), composer.cursor), ("fix quickly the bug", 11));
        assert_eq!(voice.kept, None);
        composer.replace(0, 3, "Fix");
        assert_eq!(insert_transcript(&mut composer, &mut voice, "now", true, ' '), None);
        reset_anchor(&mut composer, &mut voice);
        assert_eq!(composer.text, "Fix quickly the bug");
    }

    #[test]
    fn spaces_typed_after_the_place_stay_and_reset_takes_the_anchor_space_back() {
        let mut voice = Voice::default();
        let mut composer = input("", 0);
        anchor(&mut composer, &mut voice, 0, ' ');
        composer.insert(' ');
        assert_eq!(insert_transcript(&mut composer, &mut voice, "hello there", true, ' '), Some(1));
        assert_eq!((composer.text.as_str(), composer.cursor), ("hello there ", 12));
        assert_eq!(voice.kept.as_deref(), Some("hello there "));

        let mut composer = input("abc", 0);
        anchor(&mut composer, &mut voice, 0, ' ');
        assert_eq!(composer.text, " abc");
        reset_anchor(&mut composer, &mut voice);
        assert_eq!((composer.text.as_str(), composer.cursor), ("abc", 0));
    }

    #[test]
    fn footer_indicator_reads_like_the_reference() {
        let theme = Theme::for_name("dark");
        let text = |spans: Option<Vec<Span<'static>>>| spans.map(|spans| spans.iter().map(|span| span.content.to_string()).collect::<String>());
        assert_eq!(text(status_spans(VoiceState::Idle, false, VoiceMode::Hold, None, false, &theme)), None);
        assert_eq!(text(status_spans(VoiceState::Idle, true, VoiceMode::Hold, None, false, &theme)).as_deref(), Some("keep holding\u{2026}"));
        assert_eq!(text(status_spans(VoiceState::Recording, false, VoiceMode::Hold, None, false, &theme)).as_deref(), Some("listening\u{2026}"));
        let tap = status_spans(VoiceState::Recording, false, VoiceMode::Tap, None, false, &theme).unwrap();
        assert!(tap[0].content.ends_with(" REC"));
        assert_eq!(tap[0].style.fg, Some(theme.error));
        assert_eq!(tap[1].content, " \u{b7} tap to send");
        let pulse = |at: u64| status_spans(VoiceState::Processing, false, VoiceMode::Hold, Some(Duration::from_millis(at)), false, &theme).unwrap()[0].style.fg;
        assert_eq!(pulse(0), Some(Color::Rgb(169, 169, 169)));
        assert_eq!(pulse(500), Some(Color::Rgb(185, 185, 185)));
        assert_eq!(pulse(1_500), Some(Color::Rgb(153, 153, 153)));
        let still = status_spans(VoiceState::Processing, false, VoiceMode::Hold, Some(Duration::ZERO), true, &theme).unwrap();
        assert_eq!(still[0].style.fg, Some(theme.warning));
    }

    #[test]
    fn meter_smooths_levels_and_cycles_its_hue() {
        assert_eq!(meter(0.0, 0.05, 0), ('\u{2581}', Color::Rgb(128, 128, 128)));
        assert_eq!(meter(1.0, 0.9, 0), ('\u{2588}', Color::Rgb(224, 82, 82)));
        assert_eq!(meter(0.5, 0.5, 2_000), ('\u{2584}', Color::Rgb(82, 224, 224)));
        let once = smooth(0.0, 0.5);
        assert!((once - 0.27).abs() < 1e-6);
        assert!((smooth(once, 0.5) - (once * 0.7 + 0.27)).abs() < 1e-6);
        assert_eq!(hue_rgb(-60.0), hue_rgb(300.0));
    }
}
