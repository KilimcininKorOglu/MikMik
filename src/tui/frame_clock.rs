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

pub fn changed() {
    CHANGES.fetch_add(1, Ordering::SeqCst);
    #[cfg(test)]
    LOCAL_CHANGES.with(|changes| changes.set(changes.get() + 1));
    interrupt();
}

pub fn wake() {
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

pub fn listen<T>(events: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> Option<T> {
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

pub fn revision() -> u64 {
    CHANGES.load(Ordering::SeqCst)
}

#[cfg(test)]
pub fn local_revision() -> u64 {
    LOCAL_CHANGES.with(std::cell::Cell::get)
}

pub fn pass_at(at: Instant) {
    PASS_DUE.with(|due| {
        if due.get().is_none_or(|due| at < due) {
            due.set(Some(at));
        }
    });
}

pub fn take_pass_due() -> Option<Instant> {
    PASS_DUE.with(std::cell::Cell::take)
}

pub fn redraw_at(at: Instant) {
    DUE.with(|due| {
        if due.get().is_none_or(|due| at < due) {
            due.set(Some(at));
        }
    });
}

pub fn live() {
    redraw_at(Instant::now());
}

pub fn within(at: Instant, span: Duration) -> bool {
    let shown = at.elapsed() < span;
    if shown {
        redraw_at(at + span);
    }
    shown
}

pub fn take_due() -> Option<Instant> {
    DUE.with(std::cell::Cell::take)
}

const SETTLE_DRAWS: u8 = 2;

pub const PASS: Duration = Duration::from_millis(50);

const REST_POLL: Duration = Duration::from_secs(3600);

pub fn wait_input(until: Instant) -> std::io::Result<bool> {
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

pub fn rest(drawn: Option<u64>, floor: Instant, until: Option<Instant>) -> std::io::Result<bool> {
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
pub enum Pass {
    Skip,
    Draw,
}

#[derive(Debug, Default)]
pub struct Schedule {
    drawn: Option<u64>,
    repeats: u8,
    due: Option<Instant>,
}

impl Schedule {
    pub fn pass(&self, revision: u64, now: Instant) -> Pass {
        if self.drawn != Some(revision) || self.repeats > 0 || self.due.is_some_and(|due| now >= due) {
            Pass::Draw
        } else {
            Pass::Skip
        }
    }

    pub fn drew(&mut self, revision: u64, now: Instant, due: Option<Instant>, live: bool, wrote: bool) {
        if wrote || self.drawn != Some(revision) {
            self.repeats = SETTLE_DRAWS;
        } else {
            self.repeats = self.repeats.saturating_sub(1);
        }
        self.drawn = Some(revision);
        self.due = if live { Some(now) } else { due };
    }

    pub fn drawn(&self) -> Option<u64> {
        self.drawn
    }

    pub fn next(&self, now: Instant) -> Option<Instant> {
        if self.repeats > 0 || self.drawn.is_none() {
            Some(now)
        } else {
            self.due
        }
    }

    pub fn forget(&mut self) {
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
