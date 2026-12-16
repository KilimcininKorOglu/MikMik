use std::sync::LazyLock;
use std::time::{Duration, Instant};

use super::bash_footer::duration_text;

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

const TICK: Duration = Duration::from_secs(1);

fn shown_ms(anchor: Instant, now: Instant, epoch: Instant) -> u64 {
    let ticks = now.saturating_duration_since(epoch).as_millis() / TICK.as_millis();
    let tick = epoch + TICK * ticks as u32;
    tick.saturating_duration_since(anchor).as_millis() as u64
}

#[derive(Default)]
pub(super) struct GroupClock {
    anchor: Option<Instant>,
    shell: Option<(u64, usize)>,
}

impl GroupClock {
    pub(super) fn running(&mut self, tool_use_id: &str, name: &str, started: Instant) {
        self.anchor = Some(started);
        if name == "Bash" {
            self.shell(tool_use_id, started);
        }
    }

    pub(super) fn shell(&mut self, tool_use_id: &str, started: Instant) {
        let seconds = started.elapsed().as_secs();
        if self.shell.is_some_and(|(longest, _)| seconds <= longest) {
            return;
        }
        // Progress arrives once the command has printed something.
        if let Some(output) = crate::tools::bash::output_so_far(tool_use_id) {
            self.shell = Some((seconds, output.lines().count()));
        }
    }

    pub(super) fn elapsed(&self) -> Option<String> {
        let ms = shown_ms(self.anchor?, Instant::now(), *EPOCH);
        (ms >= 2000).then(|| format!(" \u{b7} {}", duration_text(ms, false)))
    }

    pub(super) fn hint_suffix(&self) -> Option<String> {
        let (seconds, lines) = self.shell.filter(|(seconds, _)| *seconds >= 3)?;
        let time = duration_text(seconds * 1000, false);
        Some(match lines {
            0 => format!(" ({time})"),
            1 => format!(" ({time} \u{b7} 1 line)"),
            _ => format!(" ({time} \u{b7} {lines} lines)"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_newest_call_keeps_the_time_from_two_seconds() {
        let mut clock = GroupClock::default();
        assert_eq!(clock.elapsed(), None);
        let now = Instant::now();
        clock.running("a", "Read", now - Duration::from_secs(75));
        clock.running("b", "Grep", now - Duration::from_millis(1500));
        assert_eq!(clock.elapsed(), None, "under two seconds shows nothing");
        clock.running("d", "Glob", now - Duration::from_millis(65_500));
        assert!(clock.elapsed().is_some_and(|text| text.starts_with(" \u{b7} 1m ")), "{:?}", clock.elapsed());
    }

    #[test]
    fn the_clock_reads_the_time_on_its_ticks() {
        let epoch = Instant::now();
        let anchor = epoch + Duration::from_millis(400);
        assert_eq!(shown_ms(anchor, epoch + Duration::from_millis(3000), epoch), 2600);
        assert_eq!(shown_ms(anchor, epoch + Duration::from_millis(2900), epoch), 1600);
        assert_eq!(shown_ms(anchor, epoch + Duration::from_millis(900), epoch), 0);
    }

    #[test]
    fn the_hint_names_the_longest_shell_command_and_its_lines() {
        let mut clock = GroupClock::default();
        clock.shell = Some((2, 4));
        assert_eq!(clock.hint_suffix(), None);
        clock.shell = Some((5, 0));
        assert_eq!(clock.hint_suffix().as_deref(), Some(" (5s)"));
        clock.shell = Some((5, 1));
        assert_eq!(clock.hint_suffix().as_deref(), Some(" (5s \u{b7} 1 line)"));
        clock.shell = Some((90, 12));
        assert_eq!(clock.hint_suffix().as_deref(), Some(" (1m 30s \u{b7} 12 lines)"));
    }
}
