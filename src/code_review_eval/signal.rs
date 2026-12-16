use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub(crate) struct Signal {
    flags: Vec<Arc<AtomicBool>>,
}

impl std::fmt::Debug for Signal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Signal({})", self.aborted())
    }
}

#[derive(Clone, Default, Debug)]
pub(crate) struct Controller {
    flag: Arc<AtomicBool>,
}

impl Controller {
    pub(crate) fn new() -> Controller {
        Controller::default()
    }

    pub(crate) fn signal(&self) -> Signal {
        Signal { flags: vec![self.flag.clone()] }
    }

    pub(crate) fn abort(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }
}

impl Signal {
    pub(crate) fn never() -> Signal {
        Signal::default()
    }

    pub(crate) fn aborted(&self) -> bool {
        self.flags.iter().any(|flag| flag.load(Ordering::SeqCst))
    }

    pub(crate) fn any(&self, other: &Signal) -> Signal {
        let mut flags = self.flags.clone();
        flags.extend(other.flags.iter().cloned());
        Signal { flags }
    }
}

pub(crate) trait Clock: Send + Sync {
    fn sleep(&self, ms: u64, signal: &Signal);
    fn monotonic_ms(&self) -> u64;
}

pub(crate) struct WallClock {
    start: Instant,
}

impl WallClock {
    pub(crate) fn new() -> WallClock {
        WallClock { start: Instant::now() }
    }
}

impl Clock for WallClock {
    fn sleep(&self, ms: u64, signal: &Signal) {
        let end = Instant::now() + Duration::from_millis(ms);
        while !signal.aborted() {
            let now = Instant::now();
            if now >= end {
                return;
            }
            std::thread::sleep((end - now).min(Duration::from_millis(50)));
        }
    }

    fn monotonic_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}
