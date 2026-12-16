use std::collections::{HashMap, HashSet};

const THRESHOLD: f64 = 0.3;
const DISTANCE: f64 = 100.0;
const EPSILON: f64 = 2.220_446_049_250_313e-16;
const DESCRIPTION_BUCKET: i32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bucket {
    Builtin,
    User,
    Project,
    Policy,
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    pub display: String,
    pub description: String,
    pub aliases: Vec<String>,
    pub bucket: Bucket,
    pub index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub index: usize,
    pub alias: Option<String>,
}

pub fn accepts(input: &str) -> bool {
    let Some(rest) = input.strip_prefix('/') else {
        return false;
    };
    let token = rest.split(' ').next().unwrap_or("");
    token.chars().all(is_word)
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_')
}

pub fn search(entries: &[Entry], input: &str) -> Vec<Hit> {
    search_with(entries, &mut None, input)
}

#[derive(Default)]
pub struct SearchMemo {
    entries: Vec<Entry>,
    words: Option<Vec<Vec<String>>>,
    last: Option<(String, Vec<Hit>)>,
}

impl SearchMemo {
    pub fn search(&mut self, entries: &[Entry], input: &str) -> Vec<Hit> {
        if self.entries != entries {
            self.entries = entries.to_vec();
            self.words = None;
            self.last = None;
        }
        if let Some((_, hits)) = self.last.as_ref().filter(|(seen, _)| seen == input) {
            return hits.clone();
        }
        let hits = search_with(&self.entries, &mut self.words, input);
        self.last = Some((input.to_string(), hits.clone()));
        hits
    }
}

fn description_index(entries: &[Entry]) -> Vec<Vec<String>> {
    entries.iter().map(Entry::description_words).collect()
}

fn search_with(entries: &[Entry], words: &mut Option<Vec<Vec<String>>>, input: &str) -> Vec<Hit> {
    if !accepts(input) {
        return Vec::new();
    }
    if input.contains(' ') && !input.ends_with(' ') {
        return Vec::new();
    }
    let query = input[1..].trim().to_lowercase();
    if query.is_empty() {
        // An empty query lists commands only: a skill joins the list once the
        // query matches it.
        let mut ordered: Vec<&Entry> = entries
            .iter()
            .filter(|entry| !entry.name.is_empty() && entry.bucket != Bucket::Other)
            .collect();
        // An empty query ranks purely by name: commands and skills interleave
        // alphabetically rather than grouping by kind.
        ordered.sort_by(|a, b| a.display.cmp(&b.display));
        return ordered
            .into_iter()
            .map(|entry| Hit {
                index: entry.index,
                alias: None,
            })
            .collect();
    }
    let index = Index { entries, words: words.get_or_insert_with(|| description_index(entries)) };
    let mut rows: Vec<Row> = index.fuse_search(&query);

    let bare = strip_non_alnum(&query);
    if !bare.is_empty() {
        let known: HashSet<usize> = rows.iter().map(|row| row.entry).collect();
        for entry in entries {
            if known.contains(&entry.index) {
                continue;
            }
            let hits = entry.description_hits(&bare, &index.words[entry.index]);
            if hits > 0 {
                rows.push(Row {
                    entry: entry.index,
                    bucket: DESCRIPTION_BUCKET,
                    description_hits: hits,
                    score: f64::INFINITY,
                });
            }
        }
    }

    let keys: Vec<RankKey> = rows
        .iter()
        .map(|row| {
            let entry = &entries[row.entry];
            let name = entry.name.to_lowercase();
            let display = entry.display.to_lowercase();
            let aliases: Vec<String> = entry.aliases.iter().map(|a| a.to_lowercase()).collect();
            let exact_hit = name == query || display == query;
            let alias_exact = aliases.iter().any(|alias| *alias == query);
            let name_prefix = if name.starts_with(&query) {
                name.chars().count() as f64
            } else {
                f64::INFINITY
            };
            let display_prefix = if display.starts_with(&query) {
                display.chars().count() as f64
            } else {
                f64::INFINITY
            };
            let prefix = name_prefix.min(display_prefix);
            let alias_prefix = entry
                .aliases
                .iter()
                .position(|alias| alias.to_lowercase().starts_with(&query))
                .map(|position| aliases[position].chars().count() as f64)
                .unwrap_or(f64::INFINITY);
            RankKey {
                fields: [
                    if exact_hit { 0.0 } else { 1.0 },
                    if alias_exact { 0.0 } else { 1.0 },
                    prefix,
                    alias_prefix,
                    row.bucket as f64,
                    -(row.description_hits as f64),
                ],
            }
        })
        .collect();
    let mut ranked: Vec<(RankKey, Row)> = keys.into_iter().zip(rows).collect();
    // Stable, so equal keys keep Fuse's score order.
    ranked.sort_by(|a, b| a.0.cmp(&b.0));
    ranked
        .into_iter()
        .map(|(_, row)| Hit {
            index: row.entry,
            alias: entries[row.entry]
                .aliases
                .iter()
                .find(|alias| alias.to_lowercase().starts_with(&query))
                .cloned(),
        })
        .collect()
}

#[derive(PartialEq)]
struct RankKey {
    fields: [f64; 6],
}

impl Eq for RankKey {}

impl PartialOrd for RankKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RankKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        for (left, right) in self.fields.iter().zip(other.fields.iter()) {
            match left.partial_cmp(right) {
                Some(std::cmp::Ordering::Equal) | None => continue,
                Some(order) => return order,
            }
        }
        std::cmp::Ordering::Equal
    }
}

fn strip_non_alnum(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

struct Row {
    entry: usize,
    bucket: i32,
    description_hits: i32,
    score: f64,
}

impl Entry {
    fn description_words(&self) -> Vec<String> {
        let mut words: Vec<String> = Vec::new();
        for word in self.description.to_lowercase().split_whitespace() {
            let cleaned: String = word.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
            if cleaned.is_empty() {
                continue;
            }
            if word.chars().any(|c| !c.is_ascii_alphanumeric()) {
                words.push(cleaned);
                for part in word.split(|c: char| !c.is_ascii_alphanumeric()) {
                    if !part.is_empty() {
                        words.push(part.to_string());
                    }
                }
            } else {
                words.push(cleaned);
            }
        }
        words.sort();
        words.dedup();
        words
    }

    fn description_hits(&self, bare: &str, words: &[String]) -> i32 {
        // First index whose word is not smaller than the query.
        let mut low = 0;
        let mut high = words.len();
        while low < high {
            let mid = (low + high) / 2;
            if words[mid].as_str() < bare {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        words[low..]
            .iter()
            .take_while(|word| word.starts_with(bare))
            .count() as i32
    }
}

struct Index<'a> {
    entries: &'a [Entry],
    words: &'a [Vec<String>],
}

impl<'a> Index<'a> {
    fn fuse_search(&self, query: &str) -> Vec<Row> {
        let mut rows: Vec<(usize, f64)> = Vec::new();
        for (position, entry) in self.entries.iter().enumerate() {
            let Some(score) = self.score_entry(entry, query) else {
                continue;
            };
            rows.push((position, score));
        }
        rows.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        rows.into_iter()
            .map(|(position, score)| Row {
                entry: self.entries[position].index,
                bucket: (score * 10.0).floor() as i32,
                description_hits: 0,
                score,
            })
            .collect()
    }

    fn score_entry(&self, entry: &Entry, query: &str) -> Option<f64> {
        let parts: Vec<String> = entry
            .name
            .split([':', '_', '-'])
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect();
        let part_key = (parts.len() > 1).then_some(parts);
        let display_parts: Vec<String> = entry
            .display
            .split([':', '_', '-'])
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect();
        let display_part_key = (entry.display != entry.name && display_parts.len() > 1)
            .then_some(display_parts);
        let alias_key: Option<Vec<&str>> = (!entry.aliases.is_empty())
            .then_some(entry.aliases.iter().map(String::as_str).collect());

        // (weight, values) in key order, matching the key list's weights.
        let fields: [(&str, f64, Option<Vec<&str>>); 5] = [
            ("commandName", 0.3, Some(vec![entry.name.as_str()])),
            ("displayName", 0.2, Some(vec![entry.display.as_str()])),
            (
                "partKey",
                0.2,
                part_key
                    .as_ref()
                    .map(|parts| parts.iter().map(String::as_str).collect()),
            ),
            ("aliasKey", 0.2, alias_key),
            (
                "displayPartKey",
                0.1,
                display_part_key
                    .as_ref()
                    .map(|parts| parts.iter().map(String::as_str).collect()),
            ),
        ];
        let mut score = 1.0_f64;
        let mut matched = false;
        for (_, weight, values) in fields {
            let Some(values) = values else { continue };
            for value in values {
                if value.trim().is_empty() {
                    continue;
                }
                let Some(field_score) = bitap_score(value, query) else {
                    continue;
                };
                matched = true;
                let base = if field_score == 0.0 {
                    EPSILON
                } else {
                    field_score
                };
                score *= base.powf(weight * norm(value));
            }
        }
        matched.then_some(score)
    }
}

pub(crate) fn norm(value: &str) -> f64 {
    let tokens = value
        .split(' ')
        .filter(|token| !token.is_empty())
        .count()
        .max(1);
    let raw = 1.0 / (tokens as f64).powf(0.5);
    (raw * 1000.0).round() / 1000.0
}

fn bitap_score(text: &str, pattern: &str) -> Option<f64> {
    fuse_score(text, pattern, THRESHOLD)
}

pub(crate) fn fuse_score(text: &str, pattern: &str, threshold: f64) -> Option<f64> {
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    if pattern.is_empty() {
        return None;
    }
    if text == pattern {
        return Some(0.0);
    }
    let chunks = chunks(&pattern);
    let mut total = 0.0;
    let mut matched = false;
    for (chunk, start) in &chunks {
        let alphabet = alphabet(chunk);
        match search_in(&text, chunk, &alphabet, *start, threshold) {
            Some(score) => {
                matched = true;
                total += score;
            }
            None => total += 1.0,
        }
    }
    matched.then(|| total / chunks.len() as f64)
}

const MAX_BITS: usize = 32;

fn chunks(pattern: &[char]) -> Vec<(Vec<char>, usize)> {
    if pattern.len() <= MAX_BITS {
        return vec![(pattern.to_vec(), 0)];
    }
    let mut out = Vec::new();
    let mut offset = 0;
    let tail = pattern.len() % MAX_BITS;
    let end = pattern.len() - tail;
    while offset < end {
        out.push((pattern[offset..offset + MAX_BITS].to_vec(), offset));
        offset += MAX_BITS;
    }
    if tail > 0 {
        let start = pattern.len() - MAX_BITS;
        out.push((pattern[start..].to_vec(), start));
    }
    out
}

fn alphabet(pattern: &[char]) -> HashMap<char, u32> {
    let mut map: HashMap<char, u32> = HashMap::new();
    let len = pattern.len();
    for (index, ch) in pattern.iter().enumerate() {
        *map.entry(*ch).or_insert(0) |= 1 << (len - index - 1);
    }
    map
}

fn score_for(len: usize, errors: usize, current: f64, expected: f64) -> f64 {
    let accuracy = errors as f64 / len as f64;
    accuracy + (expected - current).abs() / DISTANCE
}

fn search_in(
    text: &[char],
    pattern: &[char],
    alphabet: &HashMap<char, u32>,
    expected: usize,
    threshold: f64,
) -> Option<f64> {
    let len = pattern.len();
    let text_len = text.len();
    let h = expected.min(text_len);
    let mut best = threshold;

    // Exact substring passes: each occurrence lowers the floor the edit search
    // has to beat, which is also how Fuse scores plain substrings.
    let mut start = h;
    while start + len <= text_len {
        if text[start..start + len] == *pattern {
            let score = edit_score(len, 0, start as f64, h);
            best = best.min(score);
            start += len;
        } else {
            start += 1;
        }
    }

    let mut location: isize = -1;
    let mut previous: Vec<u32> = Vec::new();
    let mut last_score = 1.0_f64;
    let mut bin_max = len + text_len;
    let mask = 1u32 << (len - 1);

    for errors in 0..len {
        let mut bin_min = 0usize;
        let mut bin_mid = bin_max;
        while bin_min < bin_mid {
            let probe = edit_score(len, errors, (h + bin_mid) as f64, h);
            if probe <= best {
                bin_min = bin_mid;
            } else {
                bin_max = bin_mid;
            }
            bin_mid = (bin_max - bin_min) / 2 + bin_min;
        }
        bin_max = bin_mid;
        let z = (1).max((h as isize) - (bin_mid as isize) + 1) as usize;
        let end = (h + bin_mid).min(text_len) + len;
        let mut row = vec![0u32; end + 2];
        row[end + 1] = (1u32 << errors) - 1;
        let mut i = end as isize;
        let limit = z as isize;
        while i >= limit {
            let index = (i - 1) as usize;
            // Past the end of the text Fuse reads an empty character, which
            // matches no pattern letter.
            let letters = text
                .get(index)
                .and_then(|ch| alphabet.get(ch))
                .copied()
                .unwrap_or(0);
            let mut value = (row[i as usize + 1] << 1 | 1) & letters;
            if errors > 0 {
                let before = previous.get(i as usize + 1).copied().unwrap_or(0);
                let here = previous.get(i as usize).copied().unwrap_or(0);
                value |= ((before | here) << 1) | 1 | before;
            }
            row[i as usize] = value;
            if value & mask != 0 {
                last_score = edit_score(len, errors, index as f64, h);
                if last_score <= best {
                    best = last_score;
                    location = index as isize;
                    if location <= h as isize {
                        break;
                    }
                }
            }
            i -= 1;
        }
        if edit_score(len, errors + 1, h as f64, h) > best {
            break;
        }
        previous = row;
    }

    (location >= 0).then(|| last_score.max(0.001))
}

fn edit_score(len: usize, errors: usize, current: f64, expected: usize) -> f64 {
    score_for(len, errors, current, expected as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        name: &str,
        description: &str,
        aliases: &[&str],
        bucket: Bucket,
        index: usize,
    ) -> Entry {
        Entry {
            name: name.to_string(),
            display: name.to_string(),
            description: description.to_string(),
            aliases: aliases.iter().map(|a| a.to_string()).collect(),
            bucket,
            index,
        }
    }

    #[test]
    fn exact_name_scores_zero() {
        assert_eq!(bitap_score("help", "help"), Some(0.0));
    }

    #[test]
    fn the_memo_answers_as_search_does_and_follows_a_changed_catalog() {
        let mut entries = vec![
            entry("compact", "Free up context by summarizing the conversation", &[], Bucket::Builtin, 0),
            entry("color", "Set the prompt bar color", &[], Bucket::Builtin, 1),
            entry("review", "Review a pull request for bugs", &[], Bucket::Other, 2),
        ];
        let mut memo = SearchMemo::default();
        for input in ["/co", "/co", "/", "/zz", "/co", "/bugs"] {
            assert_eq!(memo.search(&entries, input), search(&entries, input), "{input}");
        }
        entries[1].description = "Summarize bugs in color".into();
        entries.push(entry("cost", "Show the session cost", &["co"], Bucket::Builtin, 3));
        for input in ["/bugs", "/co", "/summ"] {
            assert_eq!(memo.search(&entries, input), search(&entries, input), "{input}");
        }
        entries.truncate(1);
        assert_eq!(memo.search(&entries, "/co"), search(&entries, "/co"));
    }

    #[test]
    fn distant_pattern_does_not_match() {
        assert_eq!(bitap_score("debug", "help"), None);
    }

    #[test]
    fn prefix_order_prefers_shorter_names() {
        let entries = vec![
            entry(
                "code-review",
                "Review the current diff or a PR for bugs and cleanups",
                &[],
                Bucket::Other,
                0,
            ),
            entry(
                "color",
                "Set the prompt bar color for this session",
                &[],
                Bucket::Builtin,
                1,
            ),
            entry(
                "compact",
                "Free up context by summarizing the conversation so far",
                &[],
                Bucket::Builtin,
                2,
            ),
        ];
        let hits = search(&entries, "/co");
        assert_eq!(hits[0].index, 1);
        assert_eq!(hits[1].index, 2);
    }

    #[test]
    fn alias_prefix_is_reported() {
        let entries = vec![entry(
            "usage",
            "Show session cost, plan usage, and activity stats",
            &["cost", "stats"],
            Bucket::Builtin,
            0,
        )];
        let hits = search(&entries, "/cost");
        assert_eq!(hits[0].alias.as_deref(), Some("cost"));
    }

    #[test]
    fn description_words_feed_extra_hits() {
        let entries = vec![
            entry(
                "help",
                "Show help and available commands",
                &[],
                Bucket::Builtin,
                0,
            ),
            entry(
                "debug",
                "Enable debug logging for this session and help diagnose issues",
                &[],
                Bucket::Other,
                1,
            ),
        ];
        let hits = search(&entries, "/help");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].index, 0);
    }

    #[test]
    fn a_space_closes_the_menu_but_a_trailing_space_does_not() {
        let entries = vec![entry("help", "Show help", &[], Bucket::Builtin, 0)];
        assert_eq!(search(&entries, "/he").len(), 1);
        assert_eq!(search(&entries, "/he ").len(), 1);
        assert!(search(&entries, "/he x").is_empty());
        assert!(search(&entries, "/he?").is_empty());
    }
}
