//! The filter that `--from-pr` hands to the resume picker.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrFilter {
    Any,
    Number(u64),
}

impl PrFilter {
    pub fn from_flag(value: &str) -> Option<PrFilter> {
        if value.is_empty() {
            return Some(PrFilter::Any);
        }
        pr_number(value).map(PrFilter::Number)
    }

    pub fn keeps(self, linked: Option<u64>) -> bool {
        match self {
            PrFilter::Any => linked.is_some(),
            PrFilter::Number(number) => linked == Some(number),
        }
    }
}

pub struct LaunchPicker {
    pub query: Option<String>,
    pub pr: Option<PrFilter>,
    pub mode_pinned: bool,
}

fn pr_number(value: &str) -> Option<u64> {
    if let Some(number) = parse_int(value).filter(|number| *number > 0) {
        return Some(number as u64);
    }
    static URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:https?://)?[^/\s]+/[^\s]+?/(?:pull|pull-requests|-/merge_requests)/(\d+)").expect("valid PR URL pattern")
    });
    let digits = URL.captures(value)?.get(1)?.as_str();
    Some(digits.parse().unwrap_or(u64::MAX))
}

pub fn parse_int(value: &str) -> Option<i128> {
    let rest = value.trim_start();
    let (negative, rest) = match rest.as_bytes().first() {
        Some(b'-') => (true, &rest[1..]),
        Some(b'+') => (false, &rest[1..]),
        _ => (false, rest),
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let magnitude = rest[..digits].parse::<i128>().unwrap_or(i128::MAX);
    Some(if negative { -magnitude } else { magnitude })
}
