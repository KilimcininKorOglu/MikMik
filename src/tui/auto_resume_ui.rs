use std::sync::Mutex;

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::{App, SubmissionOrigin, UiItem};
use crate::auto_resume::{self, Cancel, Event, Phase, Tick};
use crate::quota_state::now_ms;

struct Clock {
    last_tick_ms: Option<f64>,
    busy: bool,
    continuation: bool,
}

static CLOCK: Mutex<Clock> = Mutex::new(Clock { last_tick_ms: None, busy: false, continuation: false });

impl App {
    fn auto_resume_busy(&self) -> bool {
        self.streaming || self.agent.is_some()
    }

    pub(super) fn record_auto_resume_handoff(&mut self, reason: Cancel, response_streaming: bool) -> bool {
        let cancelled = auto_resume::handoff(reason);
        if cancelled && !response_streaming {
            if let Some(text) = reason.handoff_notice() {
                if let Ok(mut guard) = self.rt.session.lock() {
                    if let Some(session) = guard.as_mut() {
                        if let Err(error) = session.record_warning(text) {
                            crate::skills::debug_log_at("WARN", &format!("auto-continue hand-off note not saved: {error}"));
                        }
                    }
                }
            }
        }
        cancelled
    }

    pub(super) fn service_auto_resume(&mut self) {
        auto_resume::start();
        let now = now_ms();
        let busy = self.auto_resume_busy();
        let mut clock = CLOCK.lock().unwrap_or_else(|error| error.into_inner());
        if busy && !clock.busy && !clock.continuation {
            auto_resume::turn_started(true, false);
        }
        if !busy && clock.busy {
            auto_resume::turn_ended(true);
            clock.continuation = false;
        }
        clock.busy = busy;
        match auto_resume::phase() {
            Phase::Armed { .. } => {
                let last = *clock.last_tick_ms.get_or_insert(now);
                if now - last >= auto_resume::TICK_MS {
                    clock.last_tick_ms = Some(now);
                    if auto_resume::tick(now, busy, &self.cwd, &self.model) == Tick::Fired {
                        self.items.push(UiItem::SystemNotice(auto_resume::FIRED_NOTICE.into()));
                    }
                }
                let next = clock.last_tick_ms.unwrap_or(now) + auto_resume::TICK_MS - now;
                super::frame_clock::pass_at(std::time::Instant::now() + std::time::Duration::from_millis(next.max(0.0) as u64));
            }
            _ => clock.last_tick_ms = None,
        }
        while let Some(event) = auto_resume::take_event() {
            if let Some((text, warning)) = auto_resume::event_notice(event, now) {
                self.items.push(if warning { UiItem::Warning(text) } else { UiItem::SystemNotice(text) });
            }
            if matches!(event, Event::Armed | Event::Rearmed) {
                clock.last_tick_ms = Some(now);
            }
        }
        if !busy && self.input.text.is_empty() {
            if let Some(text) = auto_resume::take_continuation() {
                clock.continuation = true;
                clock.busy = true;
                drop(clock);
                auto_resume::turn_started(false, true);
                self.submit_blocks(String::new(), vec![text], SubmissionOrigin::AutoContinuation, None);
            }
        }
        super::rate_limit_options::service(self);
    }

    pub(super) fn cancel_auto_resume(&mut self, reason: Cancel) {
        auto_resume::cancel(reason);
        self.repin();
    }

    pub(super) fn auto_resume_lines(&self) -> Vec<Line<'static>> {
        let phase = auto_resume::phase();
        let passed = match phase {
            Phase::Armed { resets_at, fire_at_ms, .. } => now_ms() >= fire_at_ms.min(resets_at * 1000.0),
            _ => false,
        };
        let Some((status, next)) = auto_resume::footer(phase, passed) else { return Vec::new() };
        let style = Style::default().fg(self.theme.text);
        vec![
            Line::from(Span::styled(format!("  \u{26a0} {status}"), style)),
            Line::from(Span::styled(format!("    {next}"), style)),
        ]
    }
}
