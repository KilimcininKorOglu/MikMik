use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::mods::ui::{Toast, ToastRun, TOAST_MS};

use super::notifications::{Notification, NotificationQueue, Priority, Segment, Tone};

static NEXT_TOAST: AtomicU64 = AtomicU64::new(1);

fn toast_plugin(key: &str) -> Option<&str> {
    key.strip_prefix("plugin-toast-").and_then(|rest| rest.split_once(':')).map(|(_, plugin)| plugin)
}

fn line_of(key: &str) -> Option<(Option<&str>, &str)> {
    let rest = key.strip_prefix("plugin-line-")?;
    let (head, plugin) = rest.split_once(':')?;
    let (uuid, own) = if head.len() > 36 { head.split_at(36) } else { (head, "") };
    if uuid.len() != 36 || !uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return None;
    }
    let own = own.strip_prefix('-').filter(|own| !own.is_empty());
    Some((own, plugin))
}

fn tone(color: Option<&str>) -> Option<Tone> {
    match color? {
        "warning" => Some(Tone::Warning),
        "error" => Some(Tone::Error),
        "success" => Some(Tone::Success),
        "suggestion" => Some(Tone::Suggestion),
        _ => None,
    }
}

fn one_line(text: &str) -> String {
    text.split(['\r', '\n']).map(str::trim).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

fn line_segments(text: &str, runs: &[ToastRun]) -> Vec<Segment> {
    let shown = one_line(text);
    let spelled = !runs.is_empty() && runs.iter().map(|run| run.text.as_str()).collect::<String>() == text;
    if spelled && runs.iter().map(|run| one_line(&run.text)).collect::<String>() == shown {
        return runs
            .iter()
            .map(|run| {
                let tone = tone(run.color.as_deref());
                Segment { text: one_line(&run.text), tone, dim: run.dim || (tone.is_none() && !run.bold), bold: run.bold }
            })
            .collect();
    }
    vec![Segment { text: shown, tone: None, dim: true, bold: false }]
}

fn is_blank(text: &str) -> bool {
    text.chars().filter(|c| !matches!(c, '\u{fe0e}' | '\u{fe0f}' | '\u{180b}'..='\u{180f}' | '\u{2800}')).all(char::is_whitespace)
}

fn gave_way(plugin: &str, key: Option<&str>, cut_short: bool) {
    let Some(key) = key else { return };
    crate::skills::debug_log_line(&format!("$.ui.toast ({plugin}): {key} gave way, {}", if cut_short { "cut short" } else { "unseen" }));
    if !cut_short {
        crate::skills::debug_log_line(&format!("{plugin}: $.ui.toast: a toast that waits to be shown gives way to the plugin's newer ones, unseen"));
    }
}

fn plugin_toast(queue: &mut NotificationQueue, toast: &Toast, now: Instant) {
    let current = queue.current();
    let shown_by = current.and_then(|note| toast_plugin(&note.key));
    let own = shown_by == Some(toast.plugin.as_str());
    let warning_shown = current.is_some_and(Notification::is_warning);
    let warning_waits = queue.waiting().iter().any(Notification::is_warning);
    let waits = warning_shown || (shown_by.is_some() && (!own || warning_waits)) || queue.waiting().iter().any(|note| toast_plugin(&note.key).is_some());
    let cut_short = !waits && own;
    let gives_way = if cut_short {
        current.map(|note| note.key.clone())
    } else {
        queue.waiting().iter().rev().find(|note| toast_plugin(&note.key) == Some(toast.plugin.as_str())).map(|note| note.key.clone())
    };
    gave_way(&toast.plugin, gives_way.as_deref(), cut_short);
    let key = format!("plugin-toast-{}:{}", NEXT_TOAST.fetch_add(1, Ordering::Relaxed), toast.plugin);
    let text = format!("{}: {}", toast.plugin, one_line(&toast.text));
    let mut note = Notification::text(key, text, None, Priority::Immediate).timeout(Duration::from_millis(toast.timeout_ms.unwrap_or(TOAST_MS)));
    note.event = true;
    note.waits_its_turn = waits;
    note.waits_for_warnings = true;
    note.invalidates = gives_way.into_iter().collect();
    queue.add(note, now);
}

fn bar_line(queue: &mut NotificationQueue, toast: &Toast, now: Instant) {
    let ours = |key: &str| line_of(key).is_some_and(|(_, plugin)| plugin == toast.plugin);
    let standing = toast.key.as_deref().and_then(|wanted| {
        queue.current().into_iter().chain(queue.waiting()).find(|note| line_of(&note.key).is_some_and(|(own, plugin)| plugin == toast.plugin && own == Some(wanted))).cloned()
    });
    if toast.is_removal || is_blank(toast.text.trim()) {
        if let Some(standing) = standing {
            queue.remove(&standing.key, now);
        }
        return;
    }
    let priority = if toast.priority.as_deref() == Some("low") { Priority::Low } else { Priority::Medium };
    let mut note = Notification::segments(String::new(), line_segments(&toast.text, &toast.runs), priority)
        .timeout(Duration::from_millis(toast.timeout_ms.unwrap_or(TOAST_MS)));
    note.event = true;
    note.displaces_nothing = true;
    note.leads_lines = toast.is_managed;
    let others_wait = queue.waiting().iter().any(|queued| !queued.displaces_nothing || queued.leads_lines || !toast.is_managed);
    if let Some(standing) = standing.as_ref().filter(|standing| standing.priority == note.priority) {
        let is_shown = queue.current().is_some_and(|shown| shown.key == standing.key);
        if !is_shown || others_wait {
            note.key = standing.key.clone();
            queue.replace(&standing.key, note);
            return;
        }
    }
    let last_own = if standing.is_none() { queue.waiting().iter().rev().find(|queued| ours(&queued.key)).cloned() } else { None };
    gave_way(&toast.plugin, last_own.as_ref().map(|note| note.key.as_str()), last_own.as_ref().is_some_and(|note| note.was_shown));
    let own_key = toast.key.as_deref().map(|key| format!("-{key}")).unwrap_or_default();
    note.key = format!("plugin-line-{}{own_key}:{}", uuid::Uuid::new_v4(), toast.plugin);
    note.invalidates = standing.iter().chain(last_own.iter()).map(|note| note.key.clone()).collect();
    queue.add(note, now);
}

pub(super) fn drain(queue: &mut NotificationQueue, now: Instant, stacks: bool) {
    for toast in crate::mods::take_toasts() {
        if stacks && !toast.bar && !toast.is_removal {
            let timeout = Duration::from_millis(toast.timeout_ms.unwrap_or(TOAST_MS));
            super::mod_toast_stack::stack().push(&toast.plugin, &one_line(&toast.text), timeout, toast.is_managed, now);
            continue;
        }
        place(queue, &toast, now);
    }
}

fn place(queue: &mut NotificationQueue, toast: &Toast, now: Instant) {
    if toast.bar {
        bar_line(queue, toast, now);
    } else if !toast.is_removal {
        plugin_toast(queue, toast, now);
    }
    let (shown, waiting) = (queue.current().map(|note| note.key.clone()), queue.waiting().len());
    crate::skills::debug_log_line(&format!("$.ui.toast: shown as {} ({waiting} queued)", shown.as_deref().unwrap_or("nothing")));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toast(plugin: &str, text: &str) -> Toast {
        Toast { plugin: plugin.into(), text: text.into(), ..Toast::default() }
    }

    fn bar(plugin: &str, key: &str, text: &str) -> Toast {
        Toast { bar: true, key: Some(key.into()), ..toast(plugin, text) }
    }

    #[test]
    fn a_plugins_newer_toast_replaces_its_waiting_one_and_waits_behind_a_warning() {
        let now = Instant::now();
        let mut queue = NotificationQueue::default();
        queue.add(Notification::text("warn", "careful", Some(Tone::Warning), Priority::High), now);
        place(&mut queue, &toast("band", "one"), now);
        place(&mut queue, &toast("band", "two"), now);
        let texts: Vec<String> = queue.waiting().iter().map(Notification::plain).collect();
        assert_eq!(texts, ["band: two"]);
        assert_eq!(queue.current().map(|note| note.key.as_str()), Some("warn"));
    }

    #[test]
    fn a_toast_with_nothing_ahead_takes_the_line_under_its_plugins_name() {
        let now = Instant::now();
        let mut queue = NotificationQueue::default();
        place(&mut queue, &toast("band", "hello\nthere"), now);
        assert_eq!(queue.current().map(Notification::plain).as_deref(), Some("band: hello there"));
    }

    #[test]
    fn a_bar_line_is_rewritten_by_its_key_and_removed_by_a_removal() {
        let now = Instant::now();
        let mut queue = NotificationQueue::default();
        place(&mut queue, &bar("ci", "checks", "3 checks failed"), now);
        let key = queue.current().map(|note| note.key.clone()).unwrap();
        assert!(key.starts_with("plugin-line-") && key.ends_with("-checks:ci"), "{key}");
        place(&mut queue, &bar("ci", "checks", "2 checks failed"), now);
        assert_eq!(queue.current().map(Notification::plain).as_deref(), Some("2 checks failed"));
        place(&mut queue, &Toast { is_removal: true, text: String::new(), ..bar("ci", "checks", "") }, now);
        assert!(queue.current().is_none());
    }

    #[test]
    fn a_bar_line_at_another_priority_takes_over_from_the_one_under_its_key() {
        let now = Instant::now();
        let mut queue = NotificationQueue::default();
        place(&mut queue, &bar("ci", "checks", "3 checks failed"), now);
        let first = queue.current().map(|note| note.key.clone()).unwrap();
        place(&mut queue, &Toast { priority: Some("low".into()), ..bar("ci", "checks", "checks quiet") }, now);
        let lines: Vec<(String, Priority)> =
            queue.current().into_iter().chain(queue.waiting()).filter(|note| line_of(&note.key).is_some()).map(|note| (note.plain(), note.priority)).collect();
        assert_eq!(lines, [("checks quiet".to_string(), Priority::Low)]);
        assert_ne!(queue.current().map(|note| note.key.clone()), Some(first), "a new line, not the old one rewritten");
        place(&mut queue, &Toast { priority: Some("low".into()), ..bar("ci", "checks", "all green") }, now);
        let lines: Vec<(String, Priority)> =
            queue.current().into_iter().chain(queue.waiting()).filter(|note| line_of(&note.key).is_some()).map(|note| (note.plain(), note.priority)).collect();
        assert_eq!(lines, [("all green".to_string(), Priority::Low)]);
    }

    #[test]
    fn an_organizations_line_leads_another_mods_line() {
        let now = Instant::now();
        let mut queue = NotificationQueue::default();
        place(&mut queue, &bar("person", "a", "mine"), now);
        place(&mut queue, &Toast { is_managed: true, ..bar("org", "b", "policy says hi") }, now);
        assert_eq!(queue.current().map(Notification::plain).as_deref(), Some("policy says hi"));
        assert!(queue.current().is_some_and(|note| note.leads_lines));
    }
}
