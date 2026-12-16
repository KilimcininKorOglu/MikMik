use std::time::Duration;

use super::notifications::{Notification, Priority, Segment, Tone};

const DAY_MS: i64 = 86_400_000;
const WINDOW_MS: i64 = 3 * DAY_MS;
const EARLIEST_MS: i64 = 1_735_689_600_000;
const LATEST_AHEAD_MS: i64 = 315_360_000_000;

pub(super) const HINT: &str = "run /login to renew";

pub(super) fn days_left() -> Option<i64> {
    if !crate::tools::remote_trigger::claude_ai_subscriber() {
        return None;
    }
    let stored = crate::oauth::load()?;
    stored.refresh_token.as_ref()?;
    days_left_at(stored.refresh_expires_at, stored.expires_at, crate::transcript::now_millis() as i64)
}

fn days_left_at(refresh_expires_at: Option<i64>, expires_at: Option<i64>, now: i64) -> Option<i64> {
    let refresh = refresh_expires_at.filter(|at| *at >= EARLIEST_MS && *at <= now + LATEST_AHEAD_MS)?;
    // An access token that outlives the refresh token by more than the
    // window is the one that counts, so nothing warns.
    if expires_at.is_some_and(|at| at > refresh + WINDOW_MS) {
        return None;
    }
    let left = refresh - now;
    if left > WINDOW_MS || left <= 0 {
        return None;
    }
    Some((left + DAY_MS - 1) / DAY_MS)
}

pub(super) fn message(days: i64) -> String {
    format!("Your login expires in {days} {}", if days == 1 { "day" } else { "days" })
}

pub(super) fn footer_notification(days: i64) -> Option<Notification> {
    if days > 1 {
        return None;
    }
    Some(
        Notification::segments(
            "oauth-expiry-warning",
            vec![
                Segment { text: message(days), tone: Some(Tone::Warning), dim: false, bold: false },
                Segment { text: format!(" \u{b7} {HINT}"), tone: None, dim: true, bold: false },
            ],
            Priority::High,
        )
        .timeout(Duration::from_secs(15)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn warns_only_within_three_days_of_the_refresh_expiry() {
        assert_eq!(days_left_at(Some(NOW + 3 * DAY_MS + 1), None, NOW), None);
        assert_eq!(days_left_at(Some(NOW + 3 * DAY_MS), None, NOW), Some(3));
        assert_eq!(days_left_at(Some(NOW + DAY_MS + 1), None, NOW), Some(2));
        assert_eq!(days_left_at(Some(NOW + 1), None, NOW), Some(1));
        assert_eq!(days_left_at(Some(NOW), None, NOW), None);
        assert_eq!(days_left_at(None, Some(NOW + DAY_MS), NOW), None);
    }

    #[test]
    fn an_access_token_outliving_the_refresh_token_silences_it() {
        let refresh = NOW + DAY_MS;
        assert_eq!(days_left_at(Some(refresh), Some(refresh + WINDOW_MS + 1), NOW), None);
        assert_eq!(days_left_at(Some(refresh), Some(refresh + WINDOW_MS), NOW), Some(1));
    }

    #[test]
    fn the_footer_repeats_it_on_the_last_day_only() {
        assert!(footer_notification(2).is_none());
        let note = footer_notification(1).unwrap();
        assert_eq!(note.plain(), "Your login expires in 1 day \u{b7} run /login to renew");
        assert_eq!(note.timeout, Duration::from_secs(15));
    }
}
