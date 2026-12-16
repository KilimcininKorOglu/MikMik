use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

static CHANGES: AtomicU64 = AtomicU64::new(0);

static WOKEN: AtomicBool = AtomicBool::new(false);

static RESTING: AtomicBool = AtomicBool::new(false);

thread_local! {
    static DUE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    static PASS_DUE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    #[cfg(test)]
    static LOCAL_CHANGES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(crate) fn changed() {
    CHANGES.fetch_add(1, Ordering::SeqCst);
    #[cfg(test)]
    LOCAL_CHANGES.with(|changes| changes.set(changes.get() + 1));
    interrupt();
}

pub(crate) fn wake() {
    WOKEN.store(true, Ordering::SeqCst);
    interrupt();
}

struct LoopWake;

impl std::task::Wake for LoopWake {
    fn wake(self: Arc<Self>) {
        wake();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        wake();
    }
}

static WAKER: LazyLock<Waker> = LazyLock::new(|| Waker::from(Arc::new(LoopWake)));

pub(super) fn listen<T>(events: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> Option<T> {
    listen_with(events, &WAKER)
}

fn listen_with<T>(events: &mut tokio::sync::mpsc::UnboundedReceiver<T>, waker: &Waker) -> Option<T> {
    // Unconstrained: a pass that spent the task's budget would otherwise
    // read as nothing sent and wake the loop at once.
    let mut receive = std::pin::pin!(tokio::task::unconstrained(std::future::poll_fn(|cx| events.poll_recv(cx))));
    match receive.as_mut().poll(&mut Context::from_waker(waker)) {
        Poll::Ready(event) => event,
        Poll::Pending => None,
    }
}

fn interrupt() {
    if RESTING.load(Ordering::SeqCst) {
        let _ = crossterm::event::wake();
    }
}

pub(super) fn revision() -> u64 {
    CHANGES.load(Ordering::SeqCst)
}

#[cfg(test)]
pub(super) fn local_revision() -> u64 {
    LOCAL_CHANGES.with(std::cell::Cell::get)
}

pub(crate) fn pass_at(at: Instant) {
    PASS_DUE.with(|due| {
        if due.get().is_none_or(|due| at < due) {
            due.set(Some(at));
        }
    });
}

pub(super) fn take_pass_due() -> Option<Instant> {
    PASS_DUE.with(std::cell::Cell::take)
}

pub(crate) fn redraw_at(at: Instant) {
    DUE.with(|due| {
        if due.get().is_none_or(|due| at < due) {
            due.set(Some(at));
        }
    });
}

pub(crate) fn live() {
    redraw_at(Instant::now());
}

pub(crate) fn within(at: Instant, span: Duration) -> bool {
    let shown = at.elapsed() < span;
    if shown {
        redraw_at(at + span);
    }
    shown
}

pub(super) fn take_due() -> Option<Instant> {
    DUE.with(std::cell::Cell::take)
}

const SETTLE_DRAWS: u8 = 2;

pub(super) const PASS: Duration = Duration::from_millis(50);

const REST_POLL: Duration = Duration::from_secs(3600);

pub(super) fn wait_input(until: Instant) -> std::io::Result<bool> {
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if crossterm::event::poll(left)? {
            return Ok(true);
        }
        if left.is_zero() || Instant::now() >= until {
            return Ok(false);
        }
    }
}

pub(super) fn rest(drawn: Option<u64>, floor: Instant, until: Option<Instant>) -> std::io::Result<bool> {
    RESTING.store(true, Ordering::SeqCst);
    let ready = loop {
        let signalled = WOKEN.load(Ordering::SeqCst) || drawn != Some(revision());
        let end = if signalled { Some(floor) } else { until.map(|until| until.max(floor)) };
        let now = Instant::now();
        let left = match end {
            Some(end) if now >= end => break Ok(false),
            Some(end) => end - now,
            None => REST_POLL,
        };
        match crossterm::event::poll(left) {
            Ok(true) => break Ok(true),
            Ok(false) => {}
            Err(error) => break Err(error),
        }
    };
    RESTING.store(false, Ordering::SeqCst);
    WOKEN.store(false, Ordering::SeqCst);
    ready
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pass {
    Skip,
    Draw,
}

#[derive(Debug, Default)]
pub(super) struct Schedule {
    drawn: Option<u64>,
    repeats: u8,
    due: Option<Instant>,
}

impl Schedule {
    pub(super) fn pass(&self, revision: u64, now: Instant) -> Pass {
        if self.drawn != Some(revision) || self.repeats > 0 || self.due.is_some_and(|due| now >= due) {
            Pass::Draw
        } else {
            Pass::Skip
        }
    }

    pub(super) fn drew(&mut self, revision: u64, now: Instant, due: Option<Instant>, live: bool, wrote: bool) {
        if wrote || self.drawn != Some(revision) {
            self.repeats = SETTLE_DRAWS;
        } else {
            self.repeats = self.repeats.saturating_sub(1);
        }
        self.drawn = Some(revision);
        self.due = if live { Some(now) } else { due };
    }

    pub(super) fn drawn(&self) -> Option<u64> {
        self.drawn
    }

    pub(super) fn next(&self, now: Instant) -> Option<Instant> {
        if self.repeats > 0 || self.drawn.is_none() {
            Some(now)
        } else {
            self.due
        }
    }

    pub(super) fn forget(&mut self) {
        self.drawn = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(schedule: &mut Schedule, start: Instant, passes: u32, revision: u64, due: Option<Instant>, writes: impl Fn(Instant) -> bool) -> Vec<u32> {
        let mut drawn = Vec::new();
        for index in 0..passes {
            let now = start + PASS * index;
            if schedule.pass(revision, now) == Pass::Draw {
                schedule.drew(revision, now, due, false, writes(now));
                drawn.push(index);
            }
        }
        drawn
    }

    #[test]
    fn an_idle_frame_without_changes_is_skipped_and_names_no_pass() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        assert_eq!(schedule.next(start), Some(start), "the first frame is owed at once");
        let drawn = run(&mut schedule, start, 60, 7, None, |now| now == start);
        assert_eq!(drawn, vec![0, 1, 2]);
        assert_eq!(schedule.next(start + PASS * 60), None);
        assert_eq!(schedule.pass(8, start + PASS * 60), Pass::Draw);
    }

    #[test]
    fn a_spinner_or_notice_frame_still_draws_at_its_tick() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        let expires = start + Duration::from_millis(730);
        let drawn = run(&mut schedule, start, 16, 1, Some(expires), |now| now == start);
        assert_eq!(drawn, vec![0, 1, 2, 15]);
        let mut schedule = Schedule::default();
        run(&mut schedule, start, 3, 1, Some(expires), |now| now == start);
        assert_eq!(schedule.next(start + PASS * 3), Some(expires));
        let mut schedule = Schedule::default();
        for index in 0..40 {
            let now = start + PASS * index;
            assert_eq!(schedule.pass(2, now), Pass::Draw, "pass {index}");
            schedule.drew(2, now, None, true, true);
            assert_eq!(schedule.next(now), Some(now), "pass {index}");
        }
    }

    #[test]
    fn a_settling_draw_that_writes_owes_two_more() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        let drawn = run(&mut schedule, start, 12, 3, None, |now| now <= start + PASS);
        assert_eq!(drawn, vec![0, 1, 2, 3]);
        assert_eq!(schedule.next(start + PASS * 12), None);
    }

    #[test]
    fn a_forgotten_frame_is_drawn_again() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        run(&mut schedule, start, 5, 1, None, |_| false);
        assert_eq!(schedule.next(start + PASS * 5), None);
        schedule.forget();
        assert_eq!(schedule.next(start + PASS * 5), Some(start + PASS * 5));
        assert_eq!(schedule.pass(1, start + PASS * 5), Pass::Draw);
    }

    #[test]
    fn the_earliest_deadline_wins() {
        let _ = take_due();
        let now = Instant::now();
        redraw_at(now + Duration::from_secs(5));
        redraw_at(now + Duration::from_secs(2));
        redraw_at(now + Duration::from_secs(9));
        assert_eq!(take_due(), Some(now + Duration::from_secs(2)));
        assert_eq!(take_due(), None);
    }

    struct Count(AtomicU64);

    impl std::task::Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn an_agent_event_from_a_plain_thread_ends_the_rest() {
        let count = Arc::new(Count(AtomicU64::new(0)));
        let waker = Waker::from(count.clone());
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        events.send(1).unwrap();
        assert_eq!(listen_with(&mut received, &waker), Some(1));
        assert_eq!(listen_with(&mut received, &waker), None);
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        let sender = events.clone();
        std::thread::spawn(move || sender.send(2).unwrap()).join().unwrap();
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert_eq!(received.try_recv().ok(), Some(2));
    }
}

#[cfg(test)]
mod detector_tests {
    use super::{local_revision, take_due};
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
        let _ = super::take_pass_due();
        app.advance_tmux_hints();
        app.plan_bypass_notice();
        app.service_notifications();
        assert_eq!(super::take_pass_due(), None, "an idle prompt's services named a deadline");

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
        assert_eq!(super::take_pass_due(), Some(shown + Duration::from_secs(8)));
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
        super::changed();
        step(&mut app, &mut last, "a timed hint shows", None);
        let due = last.due.expect("the timed hint names its end");
        tokio::time::sleep(due.saturating_duration_since(Instant::now()) + Duration::from_millis(10)).await;
        step(&mut app, &mut last, "the timed hint ends", None);

        const NOTE: &str = "detector notification";
        let note = crate::tui::notifications::Notification::text("detector-note", NOTE, None, crate::tui::notifications::Priority::Immediate)
            .timeout(Duration::from_millis(40));
        app.notifications.add(note, Instant::now());
        let _ = super::take_pass_due();
        app.notifications.tick(Instant::now());
        let due = super::take_pass_due().expect("the notification's end is named");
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
        assert_eq!(super::take_pass_due(), app.idle_cue.due());

        app.mode = crate::tui::Mode::Plan;
        app.rt.policy.lock().unwrap().bypass_available = true;
        app.plan_bypass_notice();
        let due = super::take_pass_due().expect("the notice's moment is named");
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
        super::changed();
        let mut last = pass(&mut app);
        step(&mut app, &mut last, "the draft again", Some("zq"));
        assert!(last.settles, "a plain draft's frame settles\n{}", text(&last.buffer));
        let idle = pass(&mut app);
        assert_eq!(idle.revision, last.revision, "a resting draft signalled a change\n{}", text(&idle.buffer));
        assert_eq!(idle.due, empty.due, "a resting draft named a deadline the empty prompt does not");
        last = idle;

        const HINT: &str = crate::tui::esc_clear::HINT;
        app.esc_clear.press(Instant::now() - Duration::from_millis(900));
        super::changed();
        step(&mut app, &mut last, "esc arms the clear hint", Some(HINT));
        let due = last.due.expect("the clear hint names its end");
        tokio::time::sleep(due.saturating_duration_since(Instant::now()) + Duration::from_millis(10)).await;
        step(&mut app, &mut last, "the clear hint ends", None);
        assert!(!text(&last.buffer).contains(HINT), "the expired hint is still on screen\n{}", text(&last.buffer));
        assert!(last.settles);

        app.input.set("run /model".into());
        super::changed();
        let slash = pass(&mut app);
        assert!(!app.frame_settles(), "a `/` word draws every pass\n{}", text(&slash.buffer));

        app.input.set("see @src".into());
        super::changed();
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
        let _ = super::take_pass_due();
        app.service_crons();
        assert!(!crate::tools::cron::armed(&app.rt), "a session with no saved task armed its scheduler");
        assert_eq!(super::take_pass_due(), None, "an idle session's cron service named a one-second check");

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
        let due = super::take_pass_due().expect("an armed scheduler names its next check");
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
            let _ = super::take_pass_due();
            app.service_away_summary().await;
            assert_eq!(super::take_pass_due(), None, "an idle background session named a deadline for the recap trigger");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }

        drop(std::mem::replace(&mut app.away, crate::away_summary::Away::new()));
        std::mem::forget(app);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
