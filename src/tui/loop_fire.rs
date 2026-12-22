use std::collections::HashSet;
use std::io::BufRead;

use chrono::{DateTime, Local, Timelike};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use serde_json::{json, Value};

use super::markdown::Theme;
use super::{App, UiItem};
use crate::session::ScheduledFire;
use crate::sdk_control::session::lifecycle::{self, Wakeup};
use crate::transcript::{Queued, QueuedOrigin};

const SCHEDULE_WAKEUP: &str = "ScheduleWakeup";

pub(super) struct Fire {
    pub(super) text: String,
    pub(super) loop_kind: bool,
    pub(super) folds: bool,
}

pub(super) struct Held {
    queued: Queued,
    wakeup: Wakeup,
    fire: ScheduledFire,
    companion: Option<String>,
}

pub(super) fn row_lines(text: &str, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("\u{2237} ", theme.dim_style()),
        Span::styled(text.to_string(), theme.dim_style().add_modifier(Modifier::ITALIC)),
    ]));
}

#[derive(Debug, PartialEq)]
pub(super) enum Plan {
    None,
    Veto(&'static str),
    Fold { prior: u64, since: String, uuids: Vec<String> },
}

fn loop_fire_row(row: &Value) -> bool {
    row.get("type").and_then(Value::as_str) == Some("system")
        && row.get("subtype").and_then(Value::as_str) == Some("scheduled_task_fire")
        && row.get("cronKind").and_then(Value::as_str) == Some("loop")
}

fn blocking(row: &Value) -> bool {
    row.get("type").and_then(Value::as_str) == Some("system")
        && matches!(row.get("subtype").and_then(Value::as_str), Some("scheduled_task_fire" | "compact_boundary"))
}

pub(super) fn plan(rows: &[Value]) -> Plan {
    let Some(fire) = rows.iter().rposition(loop_fire_row) else { return Plan::None };
    for row in rows[..fire].iter().rev() {
        if loop_fire_row(row) {
            break;
        }
        if blocking(row) {
            return Plan::Veto("blocking_system_before_anchor");
        }
    }
    let mut noop = false;
    let mut calls: HashSet<&str> = HashSet::new();
    for row in &rows[fire + 1..] {
        if blocking(row) {
            return Plan::Veto("blocking_system_in_span");
        }
        let content = row.pointer("/message/content");
        match row.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                for block in content.and_then(Value::as_array).into_iter().flatten() {
                    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    calls.insert(block.get("id").and_then(Value::as_str).unwrap_or_default());
                    if block.get("name").and_then(Value::as_str) == Some(SCHEDULE_WAKEUP) {
                        noop = block.pointer("/input/noop") == Some(&Value::Bool(true));
                    }
                }
            }
            Some("user") => {
                if let Some(kind) = row.get("toolDenialKind") {
                    let abort = matches!(kind.as_str(), Some("interrupted" | "cancelled"));
                    return Plan::Veto(if abort { "tool_abort" } else { "tool_denial" });
                }
                let blocks = content.and_then(Value::as_array);
                let mut results = false;
                for block in blocks.into_iter().flatten() {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                        results = true;
                        if !calls.contains(block.get("tool_use_id").and_then(Value::as_str).unwrap_or_default()) {
                            return Plan::Veto("split_tool_pair");
                        }
                    }
                }
                if !results
                    && (row.get("verifiedSlackHumanTurn") == Some(&Value::Bool(true))
                        || row.get("origin").is_some()
                        || (row.get("queuePriority").and_then(Value::as_str) != Some("later")
                            && row.get("isMeta") != Some(&Value::Bool(true))))
                {
                    return Plan::Veto("foreign_user_input");
                }
            }
            Some("attachment") if row.pointer("/attachment/type").and_then(Value::as_str) == Some("queued_command") => {
                return Plan::Veto("queued_command");
            }
            _ => {}
        }
    }
    if !noop {
        return Plan::Veto("model_reported_work");
    }
    let anchor = &rows[fire];
    let since = anchor.get("streakStartedAt").or_else(|| anchor.get("timestamp")).and_then(Value::as_str).unwrap_or_default();
    Plan::Fold {
        prior: anchor.get("noOpStreak").and_then(Value::as_u64).unwrap_or(0),
        since: since.to_string(),
        uuids: rows[fire..].iter().filter_map(|row| row.get("uuid").and_then(Value::as_str)).map(str::to_string).collect(),
    }
}

pub(super) fn stamp(at: DateTime<Local>) -> String {
    let at = at.naive_local();
    crate::tools::cron::stamp_of(at.with_second(0).and_then(|at| at.with_nanosecond(0)).unwrap_or(at))
}

pub(super) fn row_prompt(prompt: &str) -> String {
    let prompt: String = crate::scheduled_firing::loop_prompt_label(prompt).split_whitespace().collect::<Vec<_>>().join(" ");
    if prompt.chars().count() > 200 {
        let mut cut: String = prompt.chars().take(199).collect();
        cut.push('\u{2026}');
        cut
    } else {
        prompt
    }
}

fn plural(count: u64, noun: &str) -> String {
    if count == 1 { noun.to_string() } else { format!("{noun}s") }
}

fn session_rows(rt: &crate::tools::Runtime) -> Vec<Value> {
    let path = rt.session.lock().ok().and_then(|guard| guard.as_ref().map(|session| session.path.clone()));
    let Some(file) = path.and_then(|path| std::fs::File::open(path).ok()) else { return Vec::new() };
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .filter(|row| {
            matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant" | "system" | "attachment"))
                && row.get("isSidechain") != Some(&Value::Bool(true))
        })
        .collect()
}

pub(super) fn folded(items: &[UiItem]) -> Option<Vec<bool>> {
    if !items.iter().any(|item| matches!(item, UiItem::FireMarker(Fire { folds: true, .. }))) {
        return None;
    }
    let mut hidden = vec![false; items.len()];
    let mut anchor = None;
    for (index, item) in items.iter().enumerate() {
        let UiItem::FireMarker(fire) = item else { continue };
        if fire.folds {
            if let Some(start) = anchor {
                hidden[start..index].iter_mut().for_each(|hide| *hide = true);
            }
        }
        if fire.loop_kind {
            anchor = Some(index);
        }
    }
    Some(hidden)
}

pub(super) fn restored(record: &Value) -> Option<Fire> {
    if record.get("type").and_then(Value::as_str) != Some("system")
        || record.get("subtype").and_then(Value::as_str) != Some("scheduled_task_fire")
    {
        return None;
    }
    Some(Fire {
        text: record.get("content").and_then(Value::as_str)?.to_string(),
        loop_kind: loop_fire_row(record),
        folds: record.get("foldedUuids").and_then(Value::as_array).is_some_and(|uuids| !uuids.is_empty()),
    })
}

impl App {
    pub(super) fn take_loop_fires(&mut self) {
        let fired: Vec<(Queued, Wakeup)> = {
            let Ok(mut inbound) = self.rt.inbound.lock() else { return };
            if !inbound.iter().any(|item| item.origin == QueuedOrigin::Scheduled) {
                return;
            }
            let mut fired = Vec::new();
            let mut kept = std::collections::VecDeque::new();
            for item in inbound.drain(..) {
                if item.origin == QueuedOrigin::Scheduled {
                    if let Some(wakeup) = lifecycle::take_wakeup(&item.uuid) {
                        if wakeup.source == "loop_wakeup" {
                            fired.push((item, wakeup));
                            continue;
                        }
                        lifecycle::register_wakeup(&item.uuid, wakeup);
                    }
                }
                kept.push_back(item);
            }
            *inbound = kept;
            fired
        };
        for (queued, wakeup) in fired {
            let idle = !self.streaming && self.agent.is_none();
            let mut fire = ScheduledFire {
                task: format!("{:08x}", uuid::Uuid::new_v4().as_u128() as u32),
                uuid: String::new(), source: wakeup.source, text: wakeup.text,
            };
            let companion = self.mark_loop_fire(idle, Local::now(), &mut fire);
            self.loop_fires.push_back(Held { queued, wakeup, fire, companion });
        }
    }

    fn mark_loop_fire(&mut self, idle: bool, now: DateTime<Local>, fire: &mut ScheduledFire) -> Option<String> {
        let lead = format!("MikMik resuming /loop wakeup ({})", stamp(now));
        let plan = if idle { plan(&session_rows(&self.rt)) } else { Plan::None };
        let mut trailing = vec![
            ("taskId", json!(fire.task)),
            ("cron", json!(format!("{} {} * * *", now.minute(), now.hour()))),
            ("prompt", json!(row_prompt(&crate::tools::extras::loop_tick().unwrap_or_default()))),
            ("taskKind", json!("loop")),
        ];
        if idle {
            trailing.push(("cronKind", json!("loop")));
        }
        let (text, folds, companion) = match plan {
            Plan::Fold { prior, since, uuids } => {
                let streak = prior + 1;
                let began = DateTime::parse_from_rfc3339(&since).map_or(now, |at| at.with_timezone(&Local));
                trailing.push(("noOpStreak", json!(streak)));
                trailing.push(("streakStartedAt", json!(since)));
                trailing.push(("foldedUuids", json!(uuids)));
                let text = format!("{lead} \u{b7} {streak} no-op {} since {}", plural(streak, "tick"), stamp(began));
                let note = format!("[{streak} prior /loop {} found nothing actionable; loop is healthy.]", plural(streak, "wakeup"));
                (text, true, Some(note))
            }
            Plan::None | Plan::Veto(_) => (lead, false, None),
        };
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.record_dequeue();
                // A carried wakeup can be the new transcript's first use.
                if let Err(error) = session.record_tool_used("ScheduleWakeup") {
                    crate::skills::debug_log_line(&format!("Could not record wakeup tool: {error}"));
                }
                let row = session.record_system(
                    vec![("subtype", json!("scheduled_task_fire")), ("content", json!(text)), ("isMeta", json!(false))],
                    trailing,
                );
                fire.uuid = row["uuid"].as_str().unwrap().to_owned();
                if let Some(note) = &companion {
                    session.record_harness_meta(note);
                }
            }
        }
        self.items.push(UiItem::FireMarker(Fire { text, loop_kind: idle, folds }));
        self.repin();
        companion
    }

    pub(super) fn start_loop_fire(&mut self) -> bool {
        let Some(held) = self.loop_fires.pop_front() else { return false };
        if let Err(error) = self.recover_resume_before_model() {
            self.cron_failure(error.to_string());
            return true;
        }
        let prompt = held.queued.content.text_projection();
        let (fired, message) = self.scheduled_message(prompt);
        let mut wakeup = held.wakeup;
        wakeup.skills_before = self.rt.loaded_skills.lock().map_or(0, |skills| skills.len());
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.record.fire = Some(wakeup);
            }
        }
        self.begin_scheduled_turn(message, fired, held.queued.journal_entry(), Some(&held.fire), held.companion);
        self.spawn_agent(None);
        true
    }

    pub(super) fn end_loop_fire(&self) {
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.record.fire = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fire(cron_kind: Option<&str>, uuid: &str) -> Value {
        let mut row = json!({"type": "system", "subtype": "scheduled_task_fire", "uuid": uuid, "timestamp": "2026-12-10T10:00:00.000Z"});
        if let Some(kind) = cron_kind {
            row["cronKind"] = json!(kind);
        }
        row
    }

    fn tick(noop: bool) -> Vec<Value> {
        vec![
            json!({"type": "user", "uuid": "p", "isMeta": true, "message": {"role": "user", "content": "tick"}}),
            json!({"type": "assistant", "uuid": "a", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "ScheduleWakeup", "input": {"delaySeconds": 60, "noop": noop}}]}}),
            json!({"type": "user", "uuid": "r", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}}),
        ]
    }

    #[test]
    fn a_quiet_tick_after_an_idle_fire_folds_and_anything_else_vetoes() {
        assert_eq!(plan(&tick(true)), Plan::None);
        let mut rows = vec![fire(Some("loop"), "f")];
        rows.extend(tick(true));
        assert_eq!(
            plan(&rows),
            Plan::Fold { prior: 0, since: "2026-12-10T10:00:00.000Z".into(), uuids: vec!["f".into(), "p".into(), "a".into(), "r".into()] }
        );
        rows[0]["noOpStreak"] = json!(2);
        rows[0]["streakStartedAt"] = json!("2026-12-10T09:00:00.000Z");
        assert!(matches!(plan(&rows), Plan::Fold { prior: 2, ref since, .. } if since == "2026-12-10T09:00:00.000Z"));
        let mut busy = vec![fire(Some("loop"), "f")];
        busy.extend(tick(false));
        assert_eq!(plan(&busy), Plan::Veto("model_reported_work"));
        let mut typed = rows.clone();
        typed.push(json!({"type": "user", "uuid": "u", "origin": {"kind": "human"}, "message": {"role": "user", "content": "hi"}}));
        assert_eq!(plan(&typed), Plan::Veto("foreign_user_input"));
        let mut denied = rows.clone();
        denied.push(json!({"type": "user", "uuid": "d", "toolDenialKind": "interrupted", "message": {"role": "user", "content": []}}));
        assert_eq!(plan(&denied), Plan::Veto("tool_abort"));
        let mut compacted = rows.clone();
        compacted.push(json!({"type": "system", "subtype": "compact_boundary", "uuid": "c"}));
        assert_eq!(plan(&compacted), Plan::Veto("blocking_system_in_span"));
        let mut before = vec![fire(Some("loop"), "e"), fire(None, "b")];
        before.extend(rows.clone());
        assert_eq!(plan(&before), Plan::Veto("blocking_system_before_anchor"));
    }

    #[test]
    fn a_folding_row_hides_the_tick_before_it() {
        let marker = |loop_kind, folds| UiItem::FireMarker(Fire { text: String::new(), loop_kind, folds });
        let items = vec![
            UiItem::System("before".into()),
            marker(true, false),
            UiItem::System("quiet tick".into()),
            marker(true, true),
            UiItem::System("this tick".into()),
        ];
        assert_eq!(folded(&items), Some(vec![false, true, true, false, false]));
        assert_eq!(folded(&items[..3]), None);
    }

    fn queued(origin: QueuedOrigin, text: &str) -> Queued {
        Queued {
            content: crate::transcript::InputContent::Text(text.into()),
            uuid: uuid::Uuid::new_v4().to_string(),
            delivery: uuid::Uuid::new_v4().to_string(),
            arrived: crate::transcript::now_iso(),
            origin,
            priority: crate::transcript::QueuePriority::Next,
        }
    }

    #[tokio::test]
    async fn a_fired_wakeup_leaves_its_marker_and_waits_while_a_person_queued_prompt_stays() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("loop-fire-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        let tick = queued(QueuedOrigin::Scheduled, "tick");
        lifecycle::register_wakeup(&tick.uuid, Wakeup { source: "loop_wakeup", scheduled_for: None, text: "for_model", skills_before: 0 });
        let typed = queued(QueuedOrigin::User, "typed");
        app.rt.inbound.lock().unwrap().extend([tick, typed]);
        app.take_loop_fires();
        let left: Vec<String> = app.rt.inbound.lock().unwrap().iter().map(|item| item.content.text_projection()).collect();
        assert_eq!(left, ["typed"]);
        assert_eq!(app.loop_fires.len(), 1);
        let lines = app.item_lines(&app.items, false, false, 80, None, None);
        let at = lines.iter().position(|line| line.to_string().starts_with("\u{2237} MikMik resuming /loop wakeup (")).expect("fire row");
        assert!(lines[at - 1].to_string().is_empty());
        let dim = app.theme.dim_style();
        assert_eq!(lines[at].spans[1].style, dim.add_modifier(ratatui::style::Modifier::ITALIC));
        assert!(matches!(app.items.last(), Some(UiItem::FireMarker(Fire { loop_kind: true, folds: false, .. }))));
        app.items.push(UiItem::System("quiet tick".into()));
        app.items.push(UiItem::FireMarker(Fire { text: "MikMik resuming /loop wakeup (Dec 10 4:07pm) \u{b7} 1 no-op tick since Dec 10 4:05pm".into(), loop_kind: true, folds: true }));
        let shown: Vec<String> = app.item_lines(&app.items, false, false, 80, None, None).iter().map(|line| line.to_string()).collect();
        let fires = |lines: &[String]| lines.iter().filter(|line| line.contains("MikMik resuming /loop wakeup (")).count();
        assert!(!shown.iter().any(|line| line.contains("quiet tick")));
        assert_eq!(fires(&shown), 1);
        assert!(shown.iter().any(|line| line.ends_with("1 no-op tick since Dec 10 4:05pm")));
        let detailed: Vec<String> = app.item_lines(&app.items, true, false, 80, None, None).iter().map(|line| line.to_string()).collect();
        assert!(detailed.iter().any(|line| line.contains("quiet tick")));
        assert_eq!(fires(&detailed), 2);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
