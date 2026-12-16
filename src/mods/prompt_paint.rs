use std::sync::Mutex;

use serde_json::{Map, Value};

const STYLE_KEYS: [&str; 7] = ["color", "backgroundColor", "dimColor", "bold", "italic", "underline", "strikethrough"];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Run {
    pub start: usize,
    pub end: usize,
    pub style: Map<String, Value>,
    pub virtual_text: Option<String>,
}

fn with_style(mut onto: Map<String, Value>, from: &Map<String, Value>) -> Map<String, Value> {
    for key in STYLE_KEYS {
        if let Some(value) = from.get(key) {
            onto.insert(key.to_string(), value.clone());
        }
    }
    onto
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn clamp(offset: i64, len: usize) -> usize {
    offset.clamp(0, len as i64) as usize
}

fn boundaries(text: &str) -> Option<Vec<usize>> {
    if text.chars().all(|c| matches!(c, '\t' | '\n' | ' '..='~')) {
        return None;
    }
    let mut at = 0;
    let mut out = Vec::new();
    for grapheme in bun_width::graphemes::graphemes(text) {
        out.push(at);
        at += units(grapheme);
    }
    out.push(at);
    Some(out)
}

fn snap(bounds: Option<&[usize]>, offset: usize) -> usize {
    match bounds {
        None => offset,
        Some(bounds) => bounds[bounds.partition_point(|&bound| bound <= offset) - 1],
    }
}

pub(crate) fn clean_virtual_text(text: &str) -> String {
    let text = crate::policy_helpers::strip_ansi(text).replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
    let kept: String = text.chars().filter(|c| *c == '\n' || !c.is_control()).collect();
    crate::unicode_norm::nfc(&kept)
}

fn run_of(value: &Value) -> Option<(i64, i64, Map<String, Value>, Option<String>)> {
    let run = value.as_object()?;
    let start = run.get("start")?.as_i64()?;
    let end = run.get("end")?.as_i64()?;
    let style = with_style(Map::new(), run);
    Some((start, end, style, run.get("virtualText").and_then(Value::as_str).map(str::to_string)))
}

pub(crate) fn normalize(runs: &[Run], text: &str) -> Vec<Run> {
    if runs.is_empty() {
        return Vec::new();
    }
    let len = units(text);
    let bounds = boundaries(text);
    let mut events = Vec::with_capacity(2 * runs.len());
    let mut out = Vec::new();
    for (order, run) in runs.iter().enumerate() {
        let start = snap(bounds.as_deref(), run.start.min(len));
        let end = snap(bounds.as_deref(), run.end.min(len));
        if end > start {
            events.push((start, true, order));
            events.push((end, false, order));
        }
        if let Some(text) = run.virtual_text.as_deref() {
            let text = clean_virtual_text(text);
            if !text.is_empty() {
                out.push(Run { start, end: start, style: with_style(Map::new(), &run.style), virtual_text: Some(text) });
            }
        }
    }
    events.sort_unstable();
    // The last active writer wins per property. An empty style still covers its range.
    let mut writers = STYLE_KEYS.map(|_| std::collections::BTreeSet::<usize>::new());
    let mut active = 0usize;
    let mut from = 0;
    for (at, enters, order) in events {
        if from < at && active != 0 {
            let mut keys: [usize; STYLE_KEYS.len()] = std::array::from_fn(|i| i);
            keys.sort_unstable_by_key(|&i| (writers[i].first(), i));
            let mut style = Map::new();
            for i in keys {
                if let Some(&last) = writers[i].last() {
                    let key = STYLE_KEYS[i];
                    style.insert(key.to_owned(), runs[last].style[key].clone());
                }
            }
            match out.last_mut() {
                Some(last) if last.end == from && last.start != last.end && last.style == style => last.end = at,
                _ => out.push(Run { start: from, end: at, style, virtual_text: None }),
            }
        }
        from = at;
        if enters {
            active += 1;
        } else {
            active -= 1;
        }
        for (key, set) in STYLE_KEYS.iter().zip(&mut writers) {
            if runs[order].style.contains_key(*key) {
                if enters {
                    set.insert(order);
                } else {
                    set.remove(&order);
                }
            }
        }
    }
    out.sort_by_key(|run| run.start);
    out
}

fn edit_between(before: (&str, usize), after: (&str, usize)) -> (usize, usize, usize) {
    let (old, new): (Vec<u16>, Vec<u16>) = (before.0.encode_utf16().collect(), after.0.encode_utf16().collect());
    if old == new {
        return (after.1, after.1, 0);
    }
    let bound = before.1.min(after.1).min(old.len()).min(new.len());
    let prefix = (0..bound).take_while(|at| old[*at] == new[*at]).count();
    let room = old.len().min(new.len()) - prefix;
    let suffix = (0..room).take_while(|back| old[old.len() - 1 - back] == new[new.len() - 1 - back]).count();
    (prefix, old.len() - suffix, new.len() - suffix - prefix)
}

fn moved(offset: usize, (start, end, put): (usize, usize, usize), is_start: bool) -> usize {
    let past = if is_start { offset >= end } else { offset > end };
    let before = if is_start { offset < start } else { offset <= start };
    if past {
        offset + put - (end - start)
    } else if before {
        offset
    } else {
        start + if is_start { put } else { 0 }
    }
}

fn carried(runs: &[Run], edit: (usize, usize, usize)) -> Vec<Run> {
    runs.iter()
        .filter_map(|run| {
            let point = run.start == run.end;
            let start = moved(run.start, edit, true);
            let end = if point { start } else { moved(run.end, edit, false) };
            let keep = if point { edit.0 >= run.start || run.start >= edit.1 } else { end > start };
            keep.then(|| Run { start, end, ..run.clone() })
        })
        .collect()
}

#[derive(Default)]
struct Paint {
    value: String,
    cursor: usize,
    layers: Vec<(String, Vec<Run>)>,
}

impl Paint {
    fn carry(&mut self, text: &str, cursor: usize) {
        if self.value != text {
            let edit = edit_between((&self.value, self.cursor), (text, cursor));
            for (_, runs) in &mut self.layers {
                *runs = carried(runs, edit);
            }
            self.value = text.to_string();
        }
        self.cursor = cursor;
    }
}

static PAINT: Mutex<Option<Paint>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut Paint) -> T) -> T {
    f(PAINT.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(Paint::default))
}

pub(crate) fn paint_problem(args: &Value) -> Option<String> {
    let Some(decorations) = args.get("decorations").and_then(Value::as_array) else {
        return Some("takes { decorations } (an array of { start, end } runs)".into());
    };
    let text_fits = match args.get("text") {
        Some(Value::String(_)) => true,
        None => decorations.is_empty(),
        Some(_) => false,
    };
    if !text_fits {
        return Some("takes { text } (a string, the draft the runs were computed for)".into());
    }
    decorations
        .iter()
        .position(|run| run_of(run).is_none())
        .map(|index| format!("decorations[{index}] must be an object with integer start and end"))
}

pub(crate) fn paint(plugin: &str, decorations: &[Value], text: &str, draft: &str, cursor: usize) -> bool {
    if !decorations.is_empty() && draft != text {
        return false;
    }
    let len = units(draft);
    let runs: Vec<Run> = decorations
        .iter()
        .filter_map(run_of)
        .map(|(start, end, style, virtual_text)| Run { start: clamp(start, len), end: clamp(end, len), style, virtual_text })
        .collect();
    with(|paint| {
        paint.carry(draft, cursor);
        let normalized = normalize(&runs, draft);
        match paint.layers.iter_mut().find(|(owner, _)| owner == plugin) {
            Some((_, layer)) => *layer = normalized,
            None if !runs.is_empty() => paint.layers.push((plugin.to_string(), normalized)),
            None => {}
        }
    });
    true
}

pub(crate) fn forget(plugin: &str) {
    with(|paint| paint.layers.retain(|(owner, _)| owner != plugin));
}

pub(crate) fn shown(draft: &str, cursor: usize) -> Vec<Run> {
    with(|paint| {
        if paint.layers.is_empty() {
            return Vec::new();
        }
        paint.carry(draft, cursor);
        let all: Vec<Run> = paint.layers.iter().flat_map(|(_, runs)| runs.iter().cloned()).collect();
        normalize(&all, draft)
    })
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *PAINT.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(start: usize, end: usize, style: Value, virtual_text: Option<&str>) -> Run {
        Run { start, end, style: style.as_object().cloned().unwrap_or_default(), virtual_text: virtual_text.map(str::to_string) }
    }

    #[test]
    fn overlapping_runs_are_cut_merged_and_virtual_texts_lead() {
        let runs = [run(0, 4, json!({ "color": "red" }), None), run(2, 6, json!({ "bold": true }), None), run(3, 3, json!({}), Some("a\tb\r\nc\u{7}"))];
        let shown = normalize(&runs, "abcdefgh");
        assert_eq!(
            shown,
            [
                run(0, 2, json!({ "color": "red" }), None),
                run(2, 4, json!({ "color": "red", "bold": true }), None),
                run(3, 3, json!({}), Some("a    b\nc")),
                run(4, 6, json!({ "bold": true }), None),
            ]
        );
        assert!(normalize(&[run(1, 1, json!({ "bold": true }), None), run(9, 12, json!({ "bold": true }), None)], "abc").is_empty());
        assert_eq!(normalize(&[run(1, 2, json!({ "bold": true }), None)], "e\u{301}x")[0].start, 0);
    }

    #[test]
    fn nested_writers_reveal_previous_properties_and_preserve_empty_coverage() {
        let runs = [
            run(0, 8, json!({"bold": true}), None),
            run(1, 7, json!({"color": "red"}), Some("v")),
            run(2, 5, json!({"color": "green", "bold": false}), None),
            run(5, 6, json!({"color": "red"}), None),
            run(9, 10, json!({}), None),
        ];
        let actual = normalize(&runs, "0123456789");
        assert_eq!(actual, [
            run(0, 1, json!({"bold": true}), None),
            run(1, 1, json!({"color": "red"}), Some("v")),
            run(1, 2, json!({"bold": true, "color": "red"}), None),
            run(2, 5, json!({"bold": false, "color": "green"}), None),
            run(5, 7, json!({"bold": true, "color": "red"}), None),
            run(7, 8, json!({"bold": true}), None),
            run(9, 10, json!({}), None),
        ]);
    }

    #[test]
    fn a_layer_paints_only_the_draft_it_was_computed_for_and_follows_edits() {
        reset_for_test();
        let decorations = [json!({ "start": 5, "end": 5, "virtualText": " (ship)" }), json!({ "start": 0, "end": 5, "color": "warning" })];
        assert!(!paint("p", &decorations, "hello", "hello world", 11), "another draft refuses the paint");
        assert!(paint("p", &decorations, "hello world", "hello world", 11));
        let shown_now = shown("hello world", 11);
        assert_eq!(shown_now.iter().filter_map(|run| run.virtual_text.as_deref()).collect::<Vec<_>>(), [" (ship)"]);
        let after = shown(">> hello world", 2);
        assert_eq!(after.iter().map(|run| (run.start, run.end)).collect::<Vec<_>>(), [(3, 8), (8, 8)]);
        let gone = shown(">> hld", 4);
        assert!(gone.iter().all(|run| run.virtual_text.is_none()), "{gone:?}");
        assert!(paint("p", &[], "", ">> hld", 6));
        assert!(shown(">> hld", 6).is_empty());
        reset_for_test();
    }

    #[test]
    fn a_paint_argument_is_checked_as_the_reference_checks_it() {
        assert_eq!(paint_problem(&json!({ "text": "x" })).as_deref(), Some("takes { decorations } (an array of { start, end } runs)"));
        assert_eq!(paint_problem(&json!({ "decorations": [{ "start": 0, "end": 1 }] })).as_deref(), Some("takes { text } (a string, the draft the runs were computed for)"));
        assert_eq!(paint_problem(&json!({ "decorations": [] })), None);
        assert_eq!(paint_problem(&json!({ "text": "x", "decorations": [{ "start": 0, "end": 1 }] })), None);
    }
}
