use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use crate::agentview::FleetCounts;

const SWEEP: Duration = Duration::from_millis(10_000);
const TRANSIENT_RETRIES: u32 = 3;
const PULSE: Duration = Duration::from_millis(2500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tone {
    Awaiting,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pulse {
    Finished(usize),
    Tone(Tone),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Hint {
    Resting,
    Finished(usize),
    Waiting(usize, Option<Tone>),
}

impl Hint {
    pub(super) fn text(&self) -> String {
        match self {
            Hint::Resting => "\u{2190} for agents".to_string(),
            Hint::Finished(count) => format!("\u{2190} {} done", shown(*count)),
            Hint::Waiting(count, _) => format!("\u{2190} {} agent{}", shown(*count), if *count == 1 { "" } else { "s" }),
        }
    }
}

fn shown(count: usize) -> String {
    if count > 99 { "99+".to_string() } else { count.to_string() }
}

#[derive(Default)]
pub(super) struct FleetNudge {
    counts: Option<FleetCounts>,
    subscribed: bool,
    blurred: bool,
    due: Option<Instant>,
    listing: Option<Receiver<Option<FleetCounts>>>,
    again: bool,
    failures: u32,
    seen: Option<(Option<usize>, Option<usize>)>,
    pulse: Option<(Pulse, Instant)>,
}

fn own_job(session_id: &str) -> String {
    crate::bg_rv::job_id().map(str::to_string).unwrap_or_else(|| session_id.chars().take(8).collect())
}

impl FleetNudge {
    pub(super) fn tick(&mut self, available: bool, blurred: bool, session_id: &str, now: Instant, still: impl FnOnce() -> bool) {
        if available != self.subscribed {
            self.pulse = None;
        }
        if available && !self.subscribed {
            self.subscribed = true;
            self.blurred = blurred;
            if self.counts.is_none() {
                self.list(session_id);
            } else {
                self.schedule(now);
            }
        } else if !available && self.subscribed {
            self.subscribed = false;
            self.due = None;
            self.again = false;
        }
        if self.subscribed && blurred != self.blurred {
            self.blurred = blurred;
            if blurred {
                self.due = None;
            } else {
                self.failures = 0;
                self.list(session_id);
            }
        }
        self.land(session_id, now);
        if self.subscribed && self.due.is_some_and(|due| due <= now) {
            self.list(session_id);
        }
        if self.pulse.is_some_and(|(_, until)| until <= now) {
            self.pulse = None;
        }
        let seen = if available { self.counts.map(|counts| (Some(counts.needs_input), Some(counts.succeeded))) } else { None };
        let seen = seen.unwrap_or((None, None));
        if self.seen != Some(seen) {
            let before = self.seen.replace(seen).unwrap_or((None, None));
            self.react(before, seen, now, still);
        }
    }

    fn react(&mut self, (needs_before, succeeded_before): (Option<usize>, Option<usize>), (needs, succeeded): (Option<usize>, Option<usize>), now: Instant, still: impl FnOnce() -> bool) {
        let needs_changed = matches!((needs_before, needs), (Some(before), Some(after)) if before != after);
        let finished = match (succeeded_before, succeeded) {
            (Some(before), Some(after)) if after > before => Some(after - before),
            _ => None,
        };
        let waiting = needs.is_some_and(|needs| needs > 0);
        if !needs_changed && finished.is_none() {
            return;
        }
        if still() {
            return;
        }
        if !waiting {
            if let Some(count) = finished {
                self.pulse = Some((Pulse::Finished(count), now + PULSE));
            }
            return;
        }
        if !needs_changed && matches!(self.pulse, Some((Pulse::Tone(Tone::Awaiting), _))) {
            return;
        }
        let tone = if needs_changed { Tone::Awaiting } else { Tone::Done };
        self.pulse = Some((Pulse::Tone(tone), now + PULSE));
    }

    fn list(&mut self, session_id: &str) {
        self.due = None;
        if self.listing.is_some() {
            self.again = true;
            return;
        }
        let (send, receive) = mpsc::channel();
        let current = own_job(session_id);
        std::thread::spawn(move || {
            let _ = send.send(crate::agentview::fleet_counts(&current));
            super::frame_clock::wake();
        });
        self.listing = Some(receive);
    }

    fn schedule(&mut self, now: Instant) {
        self.due = Some(now + SWEEP);
    }

    fn land(&mut self, session_id: &str, now: Instant) {
        let Some(listing) = &self.listing else { return };
        let result = match listing.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            // A listing that died lists nothing (`catch{e=[]}`).
            Err(TryRecvError::Disconnected) => Some(FleetCounts::default()),
        };
        self.listing = None;
        if self.subscribed {
            self.take(result, now);
        }
        if std::mem::take(&mut self.again) && self.subscribed {
            self.list(session_id);
        }
    }

    fn take(&mut self, result: Option<FleetCounts>, now: Instant) {
        let counts = match result {
            Some(counts) => {
                self.failures = 0;
                counts
            }
            None => {
                self.failures += 1;
                if self.failures <= TRANSIENT_RETRIES {
                    if !self.blurred {
                        self.schedule(now);
                    }
                    return;
                }
                FleetCounts::default()
            }
        };
        self.counts = Some(counts);
        if counts.open > 0 && !self.blurred {
            self.schedule(now);
        }
    }

    pub(super) fn next_due(&self) -> Option<Instant> {
        let listing = self.due.filter(|_| self.subscribed);
        listing.into_iter().chain(self.pulse.map(|(_, until)| until)).min()
    }

    pub(super) fn hint(&self, available: bool, resting_expired: bool) -> Option<Hint> {
        if !available {
            return None;
        }
        let needs = self.counts.map_or(0, |counts| counts.needs_input);
        if needs == 0 {
            if let Some((Pulse::Finished(count), _)) = self.pulse {
                return Some(Hint::Finished(count));
            }
            return (!resting_expired).then_some(Hint::Resting);
        }
        let tone = match self.pulse {
            Some((Pulse::Tone(tone), _)) => Some(tone),
            _ => None,
        };
        Some(Hint::Waiting(needs, tone))
    }
}

pub(super) fn style_count(spans: &mut Vec<Span<'static>>, hint: &Hint, success: Color, warning: Color) {
    let colour = match hint {
        Hint::Resting | Hint::Waiting(_, None) => return,
        Hint::Finished(_) | Hint::Waiting(_, Some(Tone::Done)) => success,
        Hint::Waiting(_, Some(Tone::Awaiting)) => warning,
    };
    let text = hint.text();
    let Some((index, at)) = spans.iter().enumerate().find_map(|(index, span)| span.content.find(&text).map(|at| (index, at))) else {
        return;
    };
    let content = spans[index].content.to_string();
    let style = spans[index].style;
    let count_at = at + "\u{2190} ".len();
    let count_end = count_at + content[count_at..].find(' ').unwrap_or(content.len() - count_at);
    let mut replacement = vec![
        Span::styled(content[..count_at].to_string(), style),
        Span::styled(content[count_at..count_end].to_string(), Style::default().fg(colour)),
    ];
    if count_end < content.len() {
        replacement.push(Span::styled(content[count_end..].to_string(), style));
    }
    spans.splice(index..=index, replacement);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(needs_input: usize, succeeded: usize, open: usize) -> FleetCounts {
        FleetCounts { needs_input, done: succeeded, succeeded, open }
    }

    fn listed(first: FleetCounts, now: Instant) -> FleetNudge {
        let mut nudge = FleetNudge { subscribed: true, counts: Some(first), ..Default::default() };
        nudge.tick(true, false, "abcdef0123", now, || false);
        nudge
    }

    fn land(nudge: &mut FleetNudge, next: FleetCounts, now: Instant) {
        nudge.take(Some(next), now);
        nudge.tick(true, false, "abcdef0123", now, || false);
    }

    #[test]
    fn a_session_finishing_with_none_waiting_pulses_n_done_then_rests() {
        let start = Instant::now();
        let mut nudge = listed(counts(0, 1, 2), start);
        assert_eq!(nudge.hint(true, true), None);
        land(&mut nudge, counts(0, 3, 0), start);
        assert_eq!(nudge.hint(true, true), Some(Hint::Finished(2)));
        assert_eq!(nudge.hint(true, true).unwrap().text(), "\u{2190} 2 done");
        nudge.tick(true, false, "abcdef0123", start + PULSE, || false);
        assert_eq!(nudge.hint(true, true), None);
        assert_eq!(nudge.hint(true, false), Some(Hint::Resting));
    }

    #[test]
    fn no_pulse_while_motion_is_reduced() {
        let start = Instant::now();
        let mut nudge = listed(counts(0, 0, 1), start);
        nudge.take(Some(counts(0, 1, 0)), start);
        nudge.tick(true, false, "abcdef0123", start, || true);
        assert_eq!(nudge.hint(true, false), Some(Hint::Resting));
    }

    #[test]
    fn waiting_sessions_count_and_pulse_their_colour() {
        let start = Instant::now();
        let mut nudge = listed(counts(1, 0, 2), start);
        assert_eq!(nudge.hint(true, true), Some(Hint::Waiting(1, None)));
        land(&mut nudge, counts(2, 0, 2), start);
        assert_eq!(nudge.hint(true, true), Some(Hint::Waiting(2, Some(Tone::Awaiting))));
        assert_eq!(nudge.hint(true, true).unwrap().text(), "\u{2190} 2 agents");
        land(&mut nudge, counts(2, 1, 2), start);
        assert_eq!(nudge.hint(true, true), Some(Hint::Waiting(2, Some(Tone::Awaiting))));
        nudge.tick(true, false, "abcdef0123", start + PULSE, || false);
        land(&mut nudge, counts(2, 2, 2), start + PULSE);
        assert_eq!(nudge.hint(true, true), Some(Hint::Waiting(2, Some(Tone::Done))));
    }

    #[test]
    fn a_finish_seen_while_hidden_does_not_pulse_later() {
        let start = Instant::now();
        let mut nudge = listed(counts(0, 0, 1), start);
        nudge.tick(false, false, "abcdef0123", start, || false);
        nudge.counts = Some(counts(0, 1, 0));
        nudge.tick(true, false, "abcdef0123", start, || false);
        assert_eq!(nudge.hint(true, false), Some(Hint::Resting));
    }

    #[test]
    fn transient_failures_keep_the_counts_three_times() {
        let start = Instant::now();
        let mut nudge = listed(counts(1, 0, 1), start);
        for _ in 0..TRANSIENT_RETRIES {
            nudge.take(None, start);
            assert_eq!(nudge.counts, Some(counts(1, 0, 1)));
        }
        nudge.take(None, start);
        assert_eq!(nudge.counts, Some(FleetCounts::default()));
    }

    #[test]
    fn the_count_takes_its_pulse_colour() {
        let mut spans = vec![Span::raw("x \u{b7} \u{2190} 12 done \u{b7} y")];
        style_count(&mut spans, &Hint::Finished(12), Color::Green, Color::Yellow);
        let texts: Vec<&str> = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(texts, ["x \u{b7} \u{2190} ", "12", " done \u{b7} y"]);
        assert_eq!(spans[1].style.fg, Some(Color::Green));
    }

    #[test]
    fn a_pulse_end_and_the_next_listing_are_named_for_the_rest() {
        let start = Instant::now();
        let mut nudge = listed(counts(0, 1, 2), start);
        land(&mut nudge, counts(0, 3, 1), start);
        assert_eq!(nudge.next_due(), Some(start + PULSE), "the pulse's end comes first");
        nudge.tick(true, false, "abcdef0123", start + PULSE, || false);
        assert_eq!(nudge.hint(true, true), None);
        assert_eq!(nudge.next_due(), Some(start + SWEEP), "then the sweep's listing");
        nudge.tick(false, false, "abcdef0123", start + PULSE, || false);
        assert_eq!(nudge.next_due(), None, "a hidden hint lists nothing");
    }
}
