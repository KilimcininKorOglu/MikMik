use crate::updater::Version;
use serde_json::Value;

struct Endpoint {
    version: Version,
    core: [u64; 3],
    precision: usize,
}

impl Endpoint {
    fn parse(s: &str) -> Option<Self> {
        let s = s.strip_prefix('v').unwrap_or(s);
        let base = s.split(['-', '+']).next()?;
        let mut core = [0; 3];
        let mut precision = 0;
        let mut wildcard = false;
        for (i, p) in base.split('.').enumerate() {
            if i >= 3 { return None; }
            if matches!(p, "*" | "x" | "X") { wildcard = true; continue; }
            if p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit()) || (p.len() > 1 && p.starts_with('0')) { return None; }
            let number = p.parse::<u64>().ok().filter(|v| *v <= 9_007_199_254_740_991)?;
            if !wildcard { core[i] = number; precision += 1; }
        }
        let version = if precision == 3 { Version::parse(s)? } else {
            if base.len() != s.len() { return None; }
            Version::parse(&format!("{}.{}.{}", core[0], core[1], core[2]))?
        };
        Some(Self { version, core, precision })
    }

    fn upper(&self, index: usize) -> Option<Version> {
        let mut n = self.core;
        n[index] += 1;
        n[index+1..].fill(0);
        Version::parse(&format!("{}.{}.{}", n[0], n[1], n[2]))
    }

    fn compare(&self, op: &str, here: &Version) -> (bool, bool) {
        if self.precision == 0 { return (!matches!(op, "<" | ">"), false); }
        let cmp = here.order(&self.version);
        let before_upper = |i| self.upper(i).is_none_or(|hi| here.order(&hi).is_lt());
        let partial = self.precision < 3;
        let fits = match op {
            ">=" => !cmp.is_lt(), "<" => cmp.is_lt(),
            "<=" if partial => before_upper(self.precision-1), "<=" => !cmp.is_gt(),
            ">" if partial => !before_upper(self.precision-1), ">" => cmp.is_gt(),
            "~" | "~>" => !cmp.is_lt() && before_upper((self.precision-1).min(1)),
            "^" => !cmp.is_lt() && before_upper(self.core[..self.precision].iter().position(|n| *n != 0).unwrap_or(self.precision-1)),
            _ if partial => !cmp.is_lt() && before_upper(self.precision-1),
            _ => cmp.is_eq(),
        };
        let newer = !fits && (matches!(op, ">" | ">=") || (!matches!(op, "<" | "<=") && cmp.is_lt()));
        (fits, newer)
    }
}

pub(crate) fn check(value: &Value) -> Option<(bool, bool)> {
    compare_range(value.as_str()?, crate::config::VERSION)
}

pub(super) fn compare_range(range: &str, version: &str) -> Option<(bool, bool)> {
    if range.encode_utf16().count() > 256 || range.chars().any(|c| c.is_control() || matches!(c, '\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')) { return None; }
    let here = Version::parse(version)?;
    let (mut fits, mut newer) = (false, false);
    for alt in range.split("||") {
        let mut tokens = alt.split_whitespace().peekable();
        let mut ok = true;
        let mut future = true;
        while let Some(word) = tokens.next() {
            let op = [">=", "<=", "~>", ">", "<", "=", "~", "^"].into_iter().find(|op| word.starts_with(op)).unwrap_or("");
            let text = &word[op.len()..];
            let text = if text.is_empty() { tokens.next()? } else { text };
            let ep = Endpoint::parse(text)?;
            let hyphen = op.is_empty() && tokens.next_if_eq(&"-").is_some();
            let (pass, later) = ep.compare(if hyphen { ">=" } else { op }, &here);
            ok &= pass; future &= pass || later;
            if hyphen {
                let end = Endpoint::parse(tokens.next()?)?;
                let (pass, _) = end.compare("<=", &here);
                ok &= pass; future &= pass;
            }
        }
        fits |= ok; newer |= future;
    }
    Some((fits, newer))
}
