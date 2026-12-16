use bun_width::StringWidth;

#[derive(Clone, Debug, Default)]
pub(crate) struct Hint {
    pub action: Option<&'static str>,
    pub scope: Option<&'static str>,
    pub on: Vec<String>,
    pub hint: Option<String>,
    pub only_in: Option<OnlyIn>,
    pub needs_rows: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnlyIn {
    List,
    Question,
}

impl Hint {
    pub fn action(action: &'static str, scope: &'static str, hint: Option<&str>) -> Hint {
        Hint { action: Some(action), scope: Some(scope), hint: hint.map(str::to_string), ..Hint::default() }
    }

    pub fn on(key: &str, hint: &str) -> Hint {
        Hint { on: vec![key.to_string()], hint: Some(hint.to_string()), ..Hint::default() }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Declaration {
    pub hints: Vec<Hint>,
    pub node: bool,
    pub inside: bool,
    pub typing: bool,
    pub empty_list: bool,
}

impl Declaration {
    pub fn inside(hints: Vec<Hint>) -> Declaration {
        Declaration { hints, inside: true, ..Declaration::default() }
    }

    pub fn empty_list() -> Declaration {
        Declaration { inside: true, empty_list: true, ..Declaration::default() }
    }
}

const DESCRIPTIONS: &[(&str, &str)] = &[
    ("confirm:yes", "confirm"), ("confirm:no", "cancel"), ("confirm:previous", "navigate"), ("confirm:next", "navigate"),
    ("confirm:nextField", "next field"), ("confirm:previousField", "previous field"), ("confirm:toggle", "toggle"),
    ("confirm:cycleMode", "cycle mode"), ("select:next", "navigate"), ("select:previous", "navigate"),
    ("select:pageUp", "page up"), ("select:pageDown", "page down"), ("select:first", "first"), ("select:last", "last"),
    ("select:accept", "select"), ("select:cancel", "cancel"), ("abovePrompt:toggle", "hide/show plugin panel"),
    ("abovePrompt:focus", "focus plugin buttons, inputs and selects"), ("abovePrompt:next", "navigate"),
    ("abovePrompt:previous", "navigate"), ("abovePrompt:press", "press / submit / pick"),
    ("abovePrompt:leave", "back to prompt"), ("abovePrompt:highlightNext", "next option"),
    ("abovePrompt:highlightPrevious", "previous option"), ("pane:scrollUp", "scroll"), ("pane:scrollDown", "scroll"),
    ("pane:pageUp", "page up"), ("pane:pageDown", "page down"), ("pane:top", "top"), ("pane:bottom", "bottom"),
    ("pane:grow", "widen / heighten plugin panel"), ("pane:shrink", "narrow / shorten plugin panel"),
    ("pane:close", "close plugin panel"), ("pane:next", "show next plugin panel"),
    ("pane:previous", "show previous plugin panel"), ("tabs:next", "switch"), ("tabs:previous", "switch"),
    ("app:toggleReplTab", "switch tab"), ("app:toggleDiffNoiseFilter", "show/hide tests in diff panel"),
    ("app:diffFileListUp", "scroll diff panel file list"), ("app:diffFileListDown", "scroll diff panel file list"),
    ("app:toggleDiffPreSession", "show/hide pre-session changes in diff panel"),
    ("app:cycleDiffBase", "switch diff panel base"),
];

fn describe(action: &str) -> Option<String> {
    if let Some(command) = action.strip_prefix("command:") {
        return Some(command.to_string());
    }
    DESCRIPTIONS.iter().find(|(name, _)| *name == action).map(|(_, text)| text.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Move,
    Switch,
    Toggle,
    Letter,
    Enter,
    Other,
    Escape,
}

fn kind_of(name: &str) -> Option<Kind> {
    Some(match name {
        "up" | "down" | "select:previous" | "select:next" | "select:pageUp" | "select:pageDown" | "select:first"
        | "select:last" | "confirm:previous" | "confirm:next" => Kind::Move,
        "left" | "right" | "tab" | "tabs:previous" | "tabs:next" | "effortSlider:decreaseEffort"
        | "effortSlider:increaseEffort" => Kind::Switch,
        "space" | "confirm:toggle" => Kind::Toggle,
        "enter" | "return" | "select:accept" | "confirm:yes" => Kind::Enter,
        "escape" | "Esc" | "select:cancel" | "confirm:no" | "help:dismiss" => Kind::Escape,
        _ => return None,
    })
}

const PAIRS: [[&str; 2]; 4] = [
    ["select:previous", "select:next"],
    ["confirm:previous", "confirm:next"],
    ["tabs:previous", "tabs:next"],
    ["effortSlider:decreaseEffort", "effortSlider:increaseEffort"],
];

const DROPPED_FIRST: [(Kind, &str); 3] = [(Kind::Move, "navigate"), (Kind::Switch, "switch"), (Kind::Enter, "select")];

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub text: String,
    pub had_entry_without_description: bool,
    pub has_handler_inside: bool,
}

pub(crate) fn row(
    declarations: &[Declaration],
    enter_action: Option<&str>,
    undeclared_enter_action: Option<&str>,
    escape_action: Option<&str>,
    width: Option<usize>,
) -> Row {
    row_with(declarations, enter_action, undeclared_enter_action, escape_action, width, &|action, scope| {
        crate::keybindings::hint_chord(action, scope)
    })
}

struct Entry<'a> {
    hint: std::borrow::Cow<'a, Hint>,
    inside: bool,
    component_wording: bool,
}

fn component_entries<'a>(declaration: &&'a Declaration) -> Vec<Entry<'a>> {
    declaration.hints.iter().map(|hint| Entry { hint: std::borrow::Cow::Borrowed(hint), inside: declaration.inside, component_wording: true }).collect()
}

fn row_with(
    declarations: &[Declaration],
    enter_action: Option<&str>,
    undeclared_enter_action: Option<&str>,
    escape_action: Option<&str>,
    width: Option<usize>,
    chord_for: &dyn Fn(&str, &str) -> Option<String>,
) -> Row {
    use std::borrow::Cow;
    let wording: Vec<&Declaration> = declarations.iter().filter(|d| !d.node && !d.empty_list).collect();
    let empty_list_inside = declarations.iter().any(|d| d.empty_list && d.inside);
    let mut sorted = wording.clone();
    sorted.sort_by_key(|d| !d.typing);
    let typing = wording.iter().filter(|d| d.typing).count();
    let mut entries: Vec<Entry> = sorted[..typing].iter().flat_map(component_entries).collect();
    entries.extend(declarations.iter().filter(|d| d.node).rev().flat_map(|d| {
        d.hints.iter().map(|hint| Entry { hint: Cow::Borrowed(hint), inside: d.inside, component_wording: false })
    }));
    entries.extend(sorted[typing..].iter().flat_map(component_entries));
    entries.sort_by_key(|entry| !entry.inside);
    let nothing_inside = !wording.iter().any(|d| d.inside) && !entries.iter().any(|entry| entry.inside);
    let mut closing = Vec::new();
    if nothing_inside {
        if let Some(hint) = undeclared_enter_action.filter(|hint| !hint.is_empty()) {
            closing.push(Hint::on("enter", hint));
        }
    }
    if let Some(hint) = escape_action.filter(|hint| !hint.is_empty()) {
        closing.push(Hint::action("confirm:no", "Confirmation", Some(hint)));
    }
    entries.extend(closing.into_iter().map(|hint| Entry { hint: Cow::Owned(hint), inside: false, component_wording: false }));

    struct Named<'a> {
        hint: &'a Hint,
        kind: Kind,
        verb: String,
        chords: Vec<String>,
    }
    let mut missing = false;
    let mut named: Vec<Named> = Vec::new();
    for entry in &entries {
        let hint = entry.hint.as_ref();
        let resolved = match (hint.action, hint.scope) {
            (Some(action), Some(scope)) => chord_for(action, scope),
            _ => None,
        };
        let chords = match resolved {
            Some(chord) => vec![chord],
            None => hint.on.clone(),
        };
        let Some(first) = chords.first() else { continue };
        let letter = first.len() == 1 && first.bytes().all(|byte| (b'!'..=b'~').contains(&byte));
        if (typing > 0 && letter) || (hint.needs_rows && empty_list_inside) {
            continue;
        }
        let kind = kind_of(hint.action.unwrap_or(first)).or_else(|| kind_of(first)).unwrap_or(if letter { Kind::Letter } else { Kind::Other });
        let enter_wording = (kind == Kind::Enter && entry.component_wording && hint.hint.as_deref() != Some(""))
            .then_some(enter_action)
            .flatten()
            .map(str::to_string);
        let verb = enter_wording.or_else(|| hint.hint.clone()).or_else(|| describe(hint.action.unwrap_or("")));
        match verb {
            Some(verb) if !verb.is_empty() => named.push(Named { hint, kind, verb, chords }),
            Some(_) => {}
            None => missing = true,
        }
    }
    let confirming = named.iter().find(|n| n.kind == Kind::Enter).is_some_and(|n| n.verb == "confirm");
    let mut seen: Vec<String> = Vec::new();
    let mut parts: Vec<(Kind, String, String)> = Vec::new();
    for n in &named {
        let key = match n.kind {
            Kind::Enter => "enter".to_string(),
            Kind::Escape => "escape".to_string(),
            _ => format!("to {}", n.verb),
        };
        let hidden_here = n.hint.only_in == Some(if confirming { OnlyIn::List } else { OnlyIn::Question });
        if seen.contains(&key) || hidden_here {
            continue;
        }
        seen.push(key);
        let paired: Option<Vec<&Named>> = PAIRS.iter().find(|pair| pair.iter().any(|action| Some(*action) == n.hint.action)).map(|pair| {
            pair.iter().filter_map(|action| named.iter().find(|other| other.hint.action == Some(*action) && other.verb == n.verb)).collect()
        });
        let chords: Vec<&str> = match &paired {
            Some(pair) if pair.len() == 2 => pair.iter().flat_map(|other| other.chords.iter().map(String::as_str)).collect(),
            _ => n.chords.iter().map(String::as_str).collect(),
        };
        parts.push((n.kind, n.verb.clone(), crate::keybindings::chord_hint(&chords, &n.verb, false)));
    }
    parts.sort_by_key(|(kind, _, _)| *kind);
    let join = |parts: &[(Kind, String, String)]| parts.iter().map(|(_, _, text)| text.as_str()).collect::<Vec<_>>().join(" \u{b7} ");
    let mut text = join(&parts);
    for (kind, verb) in DROPPED_FIRST {
        if let Some(index) = parts.iter().position(|(k, v, _)| *k == kind && v == verb) {
            if width.is_some_and(|width| text.width() > width) {
                parts.remove(index);
                text = join(&parts);
            }
        }
    }
    Row {
        text,
        had_entry_without_description: missing,
        has_handler_inside: entries.iter().any(|entry| entry.inside && !entry.component_wording),
    }
}

pub(crate) fn dialog_row(inside: &[Declaration], keys: Vec<Hint>, enter_action: Option<&str>, escape_action: Option<&str>, width: Option<usize>) -> String {
    let mut frame = keys;
    frame.push(Hint::action("confirm:no", "Confirmation", escape_action));
    frame.push(Hint::action("app:interrupt", "Confirmation", None));
    frame.push(Hint::action("app:exit", "Confirmation", None));
    let mut declarations = vec![Declaration { hints: frame, node: true, ..Declaration::default() }];
    declarations.extend(inside.iter().cloned());
    let escape = escape_action.unwrap_or("cancel");
    let undeclared_enter = enter_action.or(if escape_action.is_some() { None } else { Some("confirm") });
    row(&declarations, enter_action, undeclared_enter, Some(escape), width).text
}

pub(crate) fn list_declaration(count: usize, accepts: bool, row_actions: &[(&str, &str)]) -> Declaration {
    let mut hints = Vec::new();
    if count > 1 {
        hints.push(Hint::action("select:previous", "Select", None));
        hints.push(Hint::action("select:next", "Select", None));
    }
    if count > 0 && accepts {
        hints.push(Hint::action("select:accept", "Select", None));
    }
    if count > 0 {
        hints.extend(row_actions.iter().map(|(key, hint)| Hint::on(key, hint)));
    }
    Declaration::inside(hints)
}

pub(crate) fn list_select(options: usize) -> Declaration {
    let mut hints = Vec::new();
    if options > 1 {
        hints.push(Hint { only_in: Some(OnlyIn::List), ..Hint::action("select:previous", "Select", None) });
        hints.push(Hint { only_in: Some(OnlyIn::List), ..Hint::action("select:next", "Select", None) });
    }
    hints.push(Hint::action("select:accept", "Select", Some("confirm")));
    Declaration::inside(hints)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chords(action: &str, scope: &str) -> Option<String> {
        match (action, scope) {
            ("select:previous", "Select") => Some("\u{2191}".into()),
            ("select:next", "Select") => Some("\u{2193}".into()),
            ("select:accept", "Select") => Some("Enter".into()),
            ("confirm:no", "Confirmation") => Some("Esc".into()),
            _ => None,
        }
    }

    fn frame(inside: &[Declaration], enter: Option<&str>, escape: Option<&str>, width: Option<usize>) -> Row {
        let mut declarations = vec![Declaration {
            hints: vec![
                Hint::action("confirm:no", "Confirmation", escape),
                Hint::action("app:interrupt", "Confirmation", None),
                Hint::action("app:exit", "Confirmation", None),
            ],
            node: true,
            ..Declaration::default()
        }];
        declarations.extend(inside.iter().cloned());
        let undeclared = enter.or(if escape.is_some() { None } else { Some("confirm") });
        row_with(&declarations, enter, undeclared, Some(escape.unwrap_or("cancel")), width, &chords)
    }

    #[test]
    fn the_row_orders_by_kind_words_enter_and_drops_navigate_when_narrow() {
        let list = list_declaration(3, true, &[("x", "stop"), ("f", "")]);
        let wide = frame(std::slice::from_ref(&list), Some("view"), Some("close"), None);
        assert_eq!(wide.text, "\u{2191}/\u{2193} to navigate \u{b7} x to stop \u{b7} enter to view \u{b7} esc to close");
        assert!(!wide.had_entry_without_description);
        let narrow = frame(&[list], Some("view"), Some("close"), Some(40));
        assert_eq!(narrow.text, "x to stop \u{b7} enter to view \u{b7} esc to close");
    }

    #[test]
    fn an_empty_frame_names_enter_and_escape() {
        assert_eq!(frame(&[], None, None, None).text, "enter to confirm \u{b7} esc to cancel");
        let single = list_declaration(1, true, &[]);
        assert_eq!(frame(&[single], None, Some("close"), None).text, "enter to select \u{b7} esc to close");
    }
}
