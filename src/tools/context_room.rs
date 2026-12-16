use std::sync::Mutex;

const SHARE: f64 = 0.7;

const RAISED_BYTES_PER_TOKEN: u64 = 3;

pub const RETRY_HINT: &str = " To read it anyway, up to what still fits in your context, call Read again with allow_large: true \u{2014} only if you genuinely need all of it or the user asked for the whole file.";

pub const NO_ROOM: &str = " Even with allow_large, this is more than fits in the context you have left this turn (other large reads in the same turn share that room).";

pub const NO_ALLOW_LARGE: &str = " allow_large is not available where this read runs; read it in parts with offset and limit.";

struct Round {
    threshold: u64,
    held: u64,
    answered: u64,
    claimed: u64,
    bytes_per_token: u64,
}

#[derive(Default)]
pub struct Slot {
    round: Mutex<Option<Round>>,
    notices: Mutex<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    pub room_tokens: Option<u64>,
    pub raised: Option<Raised>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Raised {
    pub max_tokens: u64,
    pub max_size_bytes: u64,
}

impl Slot {
    pub fn begin(&self, threshold: u64, held: u64, bytes_per_token: u64) {
        *self.lock() = Some(Round { threshold, held, answered: 0, claimed: 0, bytes_per_token });
    }

    pub fn answered(&self, tokens: u64) {
        if let Some(round) = self.lock().as_mut() {
            round.answered = tokens;
        }
    }

    pub fn claim(&self, tokens: u64) {
        if let Some(round) = self.lock().as_mut() {
            round.claimed = round.claimed.saturating_add(tokens);
        }
    }

    pub fn offer(&self, max_size_bytes: u64, max_tokens: i64) -> Offer {
        let guard = self.lock();
        let Some(round) = guard.as_ref() else {
            return Offer { room_tokens: None, raised: None };
        };
        let room = round.room();
        if room as f64 <= max_tokens as f64 {
            return Offer { room_tokens: Some(room), raised: None };
        }
        Offer {
            room_tokens: Some(room),
            raised: Some(Raised {
                max_tokens: room,
                max_size_bytes: max_size_bytes.max(room.saturating_mul(round.bytes_per_token).saturating_mul(RAISED_BYTES_PER_TOKEN)),
            }),
        }
    }

    pub fn post_notice(&self, text: String) {
        self.notices.lock().unwrap_or_else(|error| error.into_inner()).push(text);
    }

    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(|error| error.into_inner()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Round>> {
        self.round.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl Round {
    fn room(&self) -> u64 {
        let used = self.answered.max(self.held).saturating_add(self.claimed);
        let left = self.threshold as f64 - used as f64;
        if left <= 0.0 { 0 } else { (left * SHARE).floor() as u64 }
    }
}

pub fn hint(offer: &Offer, opted_in: bool, bytes: Option<u64>, tokens: Option<u64>) -> &'static str {
    if offer.room_tokens.is_none() {
        return if opted_in { NO_ALLOW_LARGE } else { "" };
    }
    let Some(raised) = offer.raised.filter(|_| !opted_in) else {
        return NO_ROOM;
    };
    if bytes.is_none_or(|bytes| bytes <= raised.max_size_bytes) && tokens.is_none_or(|tokens| tokens <= raised.max_tokens) {
        RETRY_HINT
    } else {
        NO_ROOM
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(threshold: u64, held: u64) -> Slot {
        let slot = Slot::default();
        slot.begin(threshold, held, 3);
        slot
    }

    #[test]
    fn room_is_seven_tenths_of_what_is_left() {
        assert_eq!(slot(67_000, 15_000).offer(0, 0).room_tokens, Some(36_400));
        assert_eq!(slot(67_000, 80_000).offer(0, 0).room_tokens, Some(0));
    }

    #[test]
    fn the_answer_and_claims_both_shrink_it() {
        let round = slot(100_000, 10_000);
        round.answered(40_000);
        assert_eq!(round.offer(0, 0).room_tokens, Some(42_000));
        round.claim(10_000);
        assert_eq!(round.offer(0, 0).room_tokens, Some(35_000));
    }

    #[test]
    fn only_a_room_wider_than_the_cap_raises_the_limits() {
        let wide = slot(100_000, 10_000).offer(262_144, 25_000);
        assert_eq!(wide.room_tokens, Some(62_999));
        assert_eq!(wide.raised, Some(Raised { max_tokens: 62_999, max_size_bytes: 62_999 * 3 * 3 }));
        let narrow = slot(40_000, 10_000).offer(262_144, 25_000);
        assert_eq!(narrow.room_tokens, Some(21_000));
        assert_eq!(narrow.raised, None);
        assert_eq!(Slot::default().offer(262_144, 25_000), Offer { room_tokens: None, raised: None });
    }

    #[test]
    fn a_refusal_names_allow_large_only_where_it_would_fit() {
        let wide = slot(100_000, 10_000).offer(262_144, 25_000);
        assert_eq!(hint(&wide, false, Some(300_000), None), RETRY_HINT);
        assert_eq!(hint(&wide, false, Some(900_000), None), NO_ROOM);
        assert_eq!(hint(&wide, false, None, Some(70_000)), NO_ROOM);
        assert_eq!(hint(&wide, true, Some(300_000), None), NO_ROOM);
        let narrow = slot(40_000, 10_000).offer(262_144, 25_000);
        assert_eq!(hint(&narrow, false, Some(300_000), None), NO_ROOM);
        let none = Offer { room_tokens: None, raised: None };
        assert_eq!(hint(&none, false, Some(1), None), "");
        assert_eq!(hint(&none, true, Some(1), None), NO_ALLOW_LARGE);
    }
}
