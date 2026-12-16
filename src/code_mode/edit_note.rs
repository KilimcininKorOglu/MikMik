use std::collections::HashMap;
use std::time::{Duration, Instant};

const SHOWN_LINES: usize = 12;
const LINE_CHARS: usize = 160;
const MATCH_LINES: usize = 20;
const SCORED_LINES: usize = 40;
const MAX_TEXT: usize = 2_000_000;
const DEADLINE: Duration = Duration::from_millis(100);
const MAX_WORK: usize = 500_000_000;

type Units = Vec<u16>;

fn units(text: &str) -> Units {
    text.encode_utf16().collect()
}

fn js_space(unit: u16) -> bool {
    matches!(unit, 0x09..=0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF)
}

fn trim(line: &[u16]) -> &[u16] {
    let start = line.iter().position(|unit| !js_space(*unit)).unwrap_or(line.len());
    let end = line.iter().rposition(|unit| !js_space(*unit)).map_or(start, |at| at + 1);
    &line[start..end.max(start)]
}

fn contains(hay: &[u16], needle: &[u16]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|window| window == needle)
}

fn lines(text: &[u16]) -> Vec<&[u16]> {
    let text = text.strip_suffix(&[0x0A]).unwrap_or(text);
    text.split(|unit| *unit == 0x0A).collect()
}

fn count_newlines(text: &[u16]) -> usize {
    text.iter().filter(|unit| **unit == 0x0A).count()
}

fn head(text: &[u16], n: usize) -> &[u16] {
    if text.len() <= n {
        return text;
    }
    let cut = &text[..n];
    match cut.last() {
        Some(unit) if (0xD800..=0xDBFF).contains(unit) => &cut[..n - 1],
        _ => cut,
    }
}

fn shown(line: &[u16]) -> String {
    if line.len() > LINE_CHARS {
        format!("{}\u{2026}", String::from_utf16_lossy(head(line, LINE_CHARS)))
    } else {
        String::from_utf16_lossy(line)
    }
}

fn quoted(line: &[u16], from: usize) -> String {
    static MARKS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\t\n\x0B\x0C\r\u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}\p{Cf}\p{Mn}]").expect("valid pattern")
    });
    let rest = line.get(from..).unwrap_or(&[]);
    let text = format!("{}{}", if from > 0 { "\u{2026}" } else { "" }, shown(rest));
    let json = serde_json::to_string(&text).unwrap_or_default();
    MARKS.replace_all(&json, |found: &regex::Captures| {
        let ch = found[0].chars().next().unwrap_or_default();
        format!("\\u{{{:x}}}", ch as u32)
    }).into_owned()
}

pub fn nearest(content: &str, old: &str, multiple: bool) -> String {
    let (file, old) = (units(content), units(old));
    if file.len() > MAX_TEXT || old.len() > MAX_TEXT || file.len().saturating_sub(old.len()).saturating_mul(old.len()) > MAX_WORK {
        return String::new();
    }
    let mut before: Vec<&[u16]> = Vec::new();
    if !old.is_empty() {
        let mut from = 0;
        let mut at = 0;
        while at + old.len() <= file.len() {
            if file[at..at + old.len()] == old[..] {
                before.push(&file[from..at]);
                at += old.len();
                from = at;
            } else {
                at += 1;
            }
        }
    }
    if before.len() == 1 || multiple && before.is_empty() {
        return String::new();
    }
    if before.len() > 1 {
        let inside = count_newlines(&old);
        let mut line = 1 - inside as isize;
        let mut found: Vec<isize> = Vec::new();
        for piece in before.iter().take(MATCH_LINES) {
            line += (inside + count_newlines(piece)) as isize;
            if !found.contains(&line) {
                found.push(line);
            }
        }
        let more = before.len() - before.len().min(MATCH_LINES);
        let named = found.iter().map(isize::to_string).collect::<Vec<_>>().join(", ");
        return format!("lines with a match: {named}{}", if more > 0 { format!(", and {more} more matches") } else { String::new() });
    }
    let deadline = Instant::now() + DEADLINE;
    let wanted = lines(&old);
    let have = lines(&file);
    let trimmed: Vec<&[u16]> = have.iter().map(|line| trim(line)).collect();
    let scored: Vec<(Units, HashMap<(u16, u16), usize>)> = wanted.iter().take(SCORED_LINES).map(|line| {
        let text = trim(line);
        let text = text[..text.len().min(400)].to_vec();
        let mut pairs = HashMap::new();
        for pair in text.windows(2) {
            *pairs.entry((pair[0], pair[1])).or_insert(0) += 1;
        }
        (text, pairs)
    }).collect();
    let (mut best, mut best_at) = (0f64, None);
    for start in 0..have.len() {
        if Instant::now() > deadline {
            return String::new();
        }
        let mut score = 0f64;
        for (offset, (text, pairs)) in scored.iter().enumerate() {
            let Some(line) = trimmed.get(start + offset) else { break };
            if score + (scored.len() - offset) as f64 <= best {
                break;
            }
            if text[..] == line[..] {
                score += if text.len() < 2 { 0.5 } else { 1.0 };
            } else if text.len() < 2 || line.len() > 2000 {
                continue;
            } else if contains(line, text) {
                score += 0.95;
            } else {
                let mut seen: HashMap<(u16, u16), usize> = HashMap::new();
                let mut shared = 0usize;
                for pair in line.windows(2) {
                    let key = (pair[0], pair[1]);
                    let used = seen.get(&key).copied().unwrap_or(0);
                    if used < pairs.get(&key).copied().unwrap_or(0) {
                        shared += 1;
                        seen.insert(key, used + 1);
                    }
                }
                score += 2.0 * shared as f64 / ((text.len() + line.len()) as f64 - 2.0).max(1.0);
            }
        }
        if score > best {
            best = score;
            best_at = Some(start);
        }
    }
    let counted = scored.iter().filter(|(text, _)| text.len() > 1).count();
    let Some(at) = best_at.filter(|_| counted > 0 && best / counted as f64 >= 0.5) else { return String::new() };
    let last = wanted.len() - 1;
    let empty: &[u16] = &[];
    let differs = wanted.iter().enumerate().position(|(index, line)| {
        let theirs = have.get(at + index).copied().unwrap_or(empty);
        if last == 0 {
            !contains(theirs, line)
        } else if index == 0 {
            !theirs.ends_with(line)
        } else if index == last {
            !theirs.starts_with(line)
        } else {
            theirs != *line
        }
    });
    let index = differs.unwrap_or(last);
    let mut yours = wanted.get(index).map(|line| line.to_vec()).unwrap_or_default();
    if differs.is_none() {
        yours.push(0x0A);
    }
    let theirs = have.get(at + index).copied();
    let mut same = 0;
    while same < yours.len() && theirs.is_some_and(|line| line.get(same) == Some(&yours[same])) {
        same += 1;
    }
    let from = same.saturating_sub(LINE_CHARS / 2);
    let squeeze = |text: &[u16]| text.iter().copied().filter(|unit| !js_space(*unit)).collect::<Units>();
    let only_space = theirs.is_some_and(|line| squeeze(&yours) == squeeze(line));
    let first = (at + index).saturating_sub(SHOWN_LINES / 2);
    let mut out = vec![
        format!("the closest text differs at line {}{}", at + index + 1, if only_space { ", only in white space" } else { "" }),
        format!("  yours: {}", quoted(&yours, from)),
        format!("  file:  {}", theirs.map_or_else(|| "(end of file)".to_string(), |line| quoted(line, from))),
    ];
    if last > 0 {
        out.extend(have.iter().enumerate().skip(first).take(SHOWN_LINES).map(|(number, line)| format!("  {}\t{}", number + 1, shown(line))));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::nearest;

    #[test]
    fn several_matches_name_their_lines() {
        let content = "a\nfoo\nb\nfoo\nc\nfoo\n";
        assert_eq!(nearest(content, "foo", true), "lines with a match: 2, 4, 6");
        assert_eq!(nearest("x foo y", "foo", true), "");
        assert_eq!(nearest("x y", "foo", true), "");
        let many: String = (0..25).map(|_| "z\n").collect();
        assert_eq!(nearest(&many, "z", true), format!("lines with a match: {}, and 5 more matches", (1..=20).map(|n| n.to_string()).collect::<Vec<_>>().join(", ")));
    }

    #[test]
    fn a_miss_names_the_closest_line_and_where_it_differs() {
        let content = "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n";
        let note = nearest(content, "    let x = 2;\n    println!(\"{x}\");", false);
        assert_eq!(note, "the closest text differs at line 2\n  yours: \"    let x = 2;\"\n  file:  \"    let x = 1;\"\n  1\tfn main() {\n  2\t    let x = 1;\n  3\t    println!(\"{x}\");\n  4\t}");
        assert_eq!(nearest("alpha beta\n", "alpha  beta", false), "the closest text differs at line 1, only in white space\n  yours: \"alpha  beta\"\n  file:  \"alpha beta\"");
        assert_eq!(nearest("one\ntwo\n", "completely different", false), "");
    }

    #[test]
    fn shown_text_escapes_invisible_marks() {
        let note = nearest("tab\there\n", "tab\u{a0}here", false);
        assert_eq!(note, "the closest text differs at line 1, only in white space\n  yours: \"tab\\u{a0}here\"\n  file:  \"tab\\there\"");
    }
}
