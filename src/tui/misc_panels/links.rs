pub(super) const RADIO_URL: &str = "https://clau.de/radio";

pub(super) const RADIO_OPENED: &str = "Opening Claude FM in your browser\u{2026}";
pub(super) const RADIO_FAILED: &str =
    "Couldn't open the browser. Listen at: https://clau.de/radio";

pub(super) fn radio_text(opened: bool) -> &'static str {
    if opened { RADIO_OPENED } else { RADIO_FAILED }
}

pub(in crate::tui) fn open_url(url: &str) -> bool {
    crate::platform::opener::spawn_url(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_urls_are_the_reference_sites() {
        assert_eq!(RADIO_URL, "https://clau.de/radio");
    }

    #[test]
    fn each_command_answers_with_its_sentence() {
        assert_eq!(radio_text(true), "Opening Claude FM in your browser\u{2026}");
        assert_eq!(radio_text(false), "Couldn't open the browser. Listen at: https://clau.de/radio");
    }
}
