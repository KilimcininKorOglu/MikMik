pub(crate) fn duration_text(ms: u64, hide_trailing_zeros: bool) -> String {
    if ms < 60_000 {
        return format!("{}s", ms / 1000);
    }
    let (mut days, mut hours, mut minutes) = (ms / 86_400_000, ms % 86_400_000 / 3_600_000, ms % 3_600_000 / 60_000);
    let mut seconds = ((ms % 60_000) as f64 / 1000.0).round() as u64;
    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }
    let hide = hide_trailing_zeros;
    if days > 0 {
        return if hide && hours == 0 && minutes == 0 {
            format!("{days}d")
        } else if hide && minutes == 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d {hours}h {minutes}m")
        };
    }
    if hours > 0 {
        return if hide && minutes == 0 && seconds == 0 {
            format!("{hours}h")
        } else if hide && seconds == 0 {
            format!("{hours}h {minutes}m")
        } else {
            format!("{hours}h {minutes}m {seconds}s")
        };
    }
    if minutes > 0 {
        return if hide && seconds == 0 { format!("{minutes}m") } else { format!("{minutes}m {seconds}s") };
    }
    format!("{seconds}s")
}

pub(crate) fn footer(elapsed_secs: Option<u64>, timeout_ms: Option<u64>) -> Option<String> {
    let timeout = timeout_ms.filter(|ms| *ms > 0);
    if elapsed_secs.is_none() && timeout.is_none() {
        return None;
    }
    let parts: Vec<String> = [
        elapsed_secs.map(|secs| duration_text(secs * 1000, false)),
        timeout.map(|ms| format!("timeout {}", duration_text(ms, true))),
    ]
    .into_iter()
    .flatten()
    .collect();
    Some(format!("({})", parts.join(" \u{b7} ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_round_the_way_the_reference_does() {
        assert_eq!(duration_text(0, false), "0s");
        assert_eq!(duration_text(59_999, false), "59s");
        assert_eq!(duration_text(60_000, false), "1m 0s");
        assert_eq!(duration_text(119_500, false), "2m 0s");
        assert_eq!(duration_text(3_661_000, false), "1h 1m 1s");
        assert_eq!(duration_text(90_061_000, false), "1d 1h 1m");
    }

    #[test]
    fn hiding_trailing_zeros_drops_the_empty_tail() {
        assert_eq!(duration_text(120_000, true), "2m");
        assert_eq!(duration_text(300_000, true), "5m");
        assert_eq!(duration_text(90_000, true), "1m 30s");
        assert_eq!(duration_text(3_600_000, true), "1h");
        assert_eq!(duration_text(5_400_000, true), "1h 30m");
        assert_eq!(duration_text(86_400_000, true), "1d");
        assert_eq!(duration_text(90_000_000, true), "1d 1h");
        assert_eq!(duration_text(20_000, true), "20s");
    }

    #[test]
    fn the_footer_joins_what_it_has() {
        assert_eq!(footer(Some(3), Some(120_000)).as_deref(), Some("(3s \u{b7} timeout 2m)"));
        assert_eq!(footer(Some(65), None).as_deref(), Some("(1m 5s)"));
        assert_eq!(footer(None, Some(600_000)).as_deref(), Some("(timeout 10m)"));
        assert_eq!(footer(None, Some(0)), None);
        assert_eq!(footer(None, None), None);
        assert_eq!(footer(Some(0), None).as_deref(), Some("(0s)"));
    }
}
