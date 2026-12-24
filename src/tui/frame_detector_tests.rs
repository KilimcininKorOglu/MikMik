//! Every change that an idle screen shows is signalled to the frame clock.

use super::frame_clock::{changed, local_revision, take_due, take_pass_due};
use crate::tui::App;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::Terminal;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

struct Frame {
    buffer: Buffer,
    revision: u64,
    due: Option<Instant>,
    settles: bool,
}

fn pass(app: &mut App) -> Frame {
    let settles = app.frame_settles();
    if settles {
        app.note_frame_inputs();
    }
    let revision = local_revision();
    let _ = take_due();
    let mut terminal = Terminal::new(TestBackend::new(110, 30)).expect("a test terminal");
    terminal.draw(|f| app.draw(f)).expect("a drawn frame");
    Frame { buffer: terminal.backend().buffer().clone(), revision, due: take_due(), settles }
}

fn text(buffer: &Buffer) -> String {
    let width = usize::from(buffer.area.width.max(1));
    buffer
        .content
        .chunks(width)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>().trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_signalled(step: &str, before: &Frame, after: &Frame) {
    let skipped = before.settles
        && after.settles
        && after.revision == before.revision
        && before.due.is_none_or(|due| Instant::now() < due);
    assert!(
        !skipped || after.buffer == before.buffer,
        "{step}: the screen changed with nothing signalled\n--- before ---\n{}\n--- after ---\n{}",
        text(&before.buffer),
        text(&after.buffer),
    );
}

fn step(app: &mut App, last: &mut Frame, name: &str, shown: Option<&str>) {
    let frame = pass(app);
    assert_signalled(name, last, &frame);
    if let Some(shown) = shown {
        assert!(text(&frame.buffer).contains(shown), "{name}: `{shown}` is not on screen\n{}", text(&frame.buffer));
    }
    *last = frame;
}

#[tokio::test]
async fn every_change_an_idle_prompt_shows_is_signalled() {
    let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("frame-detector-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let (mut app, _events) = App::for_test(&cwd);
    let mut last = pass(&mut app);
    step(&mut app, &mut last, "the opening frame again", None);
    assert!(last.settles, "an idle prompt's frame settles\n{}", text(&last.buffer));
    let _ = take_pass_due();
    app.advance_tmux_hints();
    app.plan_bypass_notice();
    app.service_notifications();
    assert_eq!(take_pass_due(), None, "an idle prompt's services named a deadline");

    let idle = pass(&mut app);
    assert_eq!(idle.revision, last.revision, "an idle pass signalled a change\n{}", text(&idle.buffer));
    assert_signalled("an idle pass", &last, &idle);
    last = idle;

    const HINT: &str = "detector tmux hint";
    app.tmux_hints.push_back(HINT);
    app.tmux_hints_released = true;
    app.advance_tmux_hints();
    step(&mut app, &mut last, "a tmux hint shows", Some(HINT));
    let (_, shown) = app.tmux_hint.expect("the hint is up");
    assert_eq!(take_pass_due(), Some(shown + Duration::from_secs(8)));
    app.tmux_hint = app.tmux_hint.map(|(hint, at)| (hint, at - Duration::from_secs(9)));
    step(&mut app, &mut last, "the hint's time passes", Some(HINT));
    app.advance_tmux_hints();
    step(&mut app, &mut last, "the tmux hint goes", None);
    assert!(!text(&last.buffer).contains(HINT), "the expired hint is still on screen\n{}", text(&last.buffer));

    app.update_installed.store(true, Ordering::SeqCst);
    step(&mut app, &mut last, "an update installs", None);
    let installed = crate::updater::installed_notice();
    let head: String = installed.chars().take(20).collect();
    assert!(text(&last.buffer).contains(&head), "the update notice is not on screen\n{}", text(&last.buffer));

    const SUGGESTION: &str = "detector suggestion";
    let task = tokio::spawn(async { Some(SUGGESTION.to_string()) });
    while !task.is_finished() {
        tokio::task::yield_now().await;
    }
    app.suggestion_task = Some(task);
    app.reap_prompt_suggestion().await;
    step(&mut app, &mut last, "a prompt suggestion lands", Some(SUGGESTION));

    app.search_hint_at = Some(Instant::now() - Duration::from_millis(4_900));
    changed();
    step(&mut app, &mut last, "a timed hint shows", None);
    let due = last.due.expect("the timed hint names its end");
    tokio::time::sleep(due.saturating_duration_since(Instant::now()) + Duration::from_millis(10)).await;
    step(&mut app, &mut last, "the timed hint ends", None);

    const NOTE: &str = "detector notification";
    let note = crate::tui::notifications::Notification::text("detector-note", NOTE, None, crate::tui::notifications::Priority::Immediate)
        .timeout(Duration::from_millis(40));
    app.notifications.add(note, Instant::now());
    let _ = take_pass_due();
    app.notifications.tick(Instant::now());
    let due = take_pass_due().expect("the notification's end is named");
    assert!(due <= Instant::now() + Duration::from_millis(40), "the notification's end is named");
    step(&mut app, &mut last, "a notification shows", Some(NOTE));
    tokio::time::sleep(due.saturating_duration_since(Instant::now()) + Duration::from_millis(10)).await;
    app.notifications.tick(Instant::now());
    step(&mut app, &mut last, "the notification goes", None);
    assert!(!text(&last.buffer).contains(NOTE), "the expired notification is still on screen\n{}", text(&last.buffer));

    let now = Instant::now();
    app.idle_cue.completed(now);
    app.service_notifications();
    assert!(app.idle_cue.due().is_some_and(|due| due > now), "the idle notification is armed");
    assert_eq!(take_pass_due(), app.idle_cue.due());

    app.mode = crate::tui::Mode::Plan;
    app.rt.policy.lock().unwrap().bypass_available = true;
    app.plan_bypass_notice();
    let due = take_pass_due().expect("the notice's moment is named");
    assert!(due <= Instant::now() + Duration::from_millis(800), "the notice is named for 800 ms on");
    app.plan_bypass_since = app.plan_bypass_since.map(|since| since - Duration::from_secs(1));
    app.plan_bypass_notice();
    step(&mut app, &mut last, "the plan-mode bypass notice shows", Some("Session was started with bypass"));

    let idle = pass(&mut app);
    step(&mut app, &mut last, "the frame at rest", None);
    assert_eq!(pass(&mut app).revision, idle.revision, "an idle pass signalled a change");

    std::mem::forget(app);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn a_draft_at_rest_settles_and_names_each_change() {
    let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("frame-draft-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let (mut app, _events) = App::for_test(&cwd);
    let empty = pass(&mut app);
    app.input.set("zq".into());
    changed();
    let mut last = pass(&mut app);
    step(&mut app, &mut last, "the draft again", Some("zq"));
    assert!(last.settles, "a plain draft's frame settles\n{}", text(&last.buffer));
    let idle = pass(&mut app);
    assert_eq!(idle.revision, last.revision, "a resting draft signalled a change\n{}", text(&idle.buffer));
    assert_eq!(idle.due, empty.due, "a resting draft named a deadline the empty prompt does not");
    last = idle;

    const HINT: &str = crate::tui::esc_clear::HINT;
    app.esc_clear.press(Instant::now() - Duration::from_millis(900));
    changed();
    step(&mut app, &mut last, "esc arms the clear hint", Some(HINT));
    let due = last.due.expect("the clear hint names its end");
    tokio::time::sleep(due.saturating_duration_since(Instant::now()) + Duration::from_millis(10)).await;
    step(&mut app, &mut last, "the clear hint ends", None);
    assert!(!text(&last.buffer).contains(HINT), "the expired hint is still on screen\n{}", text(&last.buffer));
    assert!(last.settles);

    app.input.set("run /model".into());
    changed();
    let slash = pass(&mut app);
    assert!(!app.frame_settles(), "a `/` word draws every pass\n{}", text(&slash.buffer));

    app.input.set("see @src".into());
    changed();
    let at = pass(&mut app);
    assert!(!app.frame_settles(), "an `@` query out draws every pass\n{}", text(&at.buffer));

    std::mem::forget(app);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn the_cron_check_wakes_no_idle_session_until_a_task_arms_it() {
    let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("frame-cron-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let (mut app, _events) = App::for_test(&cwd);
    let _ = crate::tools::cron::initialize(&app.rt, chrono::Local::now().naive_local());
    let _ = take_pass_due();
    app.service_crons();
    assert!(!crate::tools::cron::armed(&app.rt), "a session with no saved task armed its scheduler");
    assert_eq!(take_pass_due(), None, "an idle session's cron service named a one-second check");

    let created = (chrono::Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
    let records = vec![
        serde_json::json!({"type": "assistant", "timestamp": created, "message": {"content": [
            {"type": "tool_use", "id": "toolu_cron", "name": "CronCreate", "input": {"cron": "0 9 * * *", "prompt": "detector cron", "recurring": true}}
        ]}}),
        serde_json::json!({"type": "user", "toolUseResult": {"id": "c0ffee01", "recurring": true}, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_cron"}
        ]}}),
    ];
    assert_eq!(crate::tools::cron::resurrect_session_tasks(&app.rt, &records), 1, "the resumed task comes back");
    assert!(crate::tools::cron::armed(&app.rt), "a resumed task arms the scheduler");
    let before = Instant::now();
    app.service_crons();
    let due = take_pass_due().expect("an armed scheduler names its next check");
    assert!(due > before && due <= Instant::now() + Duration::from_secs(1), "the check comes a second on");

    std::mem::forget(app);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn an_idle_background_session_names_no_deadline_for_the_recap_trigger() {
    let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("frame-recap-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let (mut app, _events) = App::for_test(&cwd);
    app.away.watch_trigger_at(cwd.join(crate::away_summary::TRIGGER_FILE));
    for _ in 0..3 {
        let _ = take_pass_due();
        app.service_away_summary().await;
        assert_eq!(take_pass_due(), None, "an idle background session named a deadline for the recap trigger");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    drop(std::mem::replace(&mut app.away, crate::away_summary::Away::new()));
    std::mem::forget(app);
    let _ = std::fs::remove_dir_all(&cwd);
}
