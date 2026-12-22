use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const HIGH_BYTES: u64 = 1_610_612_736;
pub const CRITICAL_BYTES: u64 = 2_684_354_560;
const POLL: Duration = Duration::from_secs(10);

struct Sample {
    started: Instant,
    taken: Option<Instant>,
    heap: Option<u64>,
}

static SAMPLE: Mutex<Option<Sample>> = Mutex::new(None);

pub fn critical_heap() -> Option<u64> {
    let now = Instant::now();
    let mut guard = SAMPLE.lock().unwrap_or_else(|error| error.into_inner());
    let sample = guard.get_or_insert(Sample { started: now, taken: None, heap: None });
    if now.duration_since(sample.taken.unwrap_or(sample.started)) >= POLL {
        sample.taken = Some(now);
        sample.heap = heap_in_use();
    }
    sample.heap.filter(|&heap| heap >= CRITICAL_BYTES)
}

pub fn row(heap: u64, fullscreen: bool) -> String {
    format!(
        "Critical memory usage ({}) \u{b7} restart and resume with mikmik --continue{}",
        crate::plugin_eval::graders::format_bytes(heap),
        if fullscreen { "" } else { ", or run /compact" }
    )
}

#[cfg(target_os = "macos")]
fn heap_in_use() -> Option<u64> {
    let mut stats = libc::malloc_statistics_t { blocks_in_use: 0, size_in_use: 0, max_size_in_use: 0, size_allocated: 0 };
    // A null zone sums the statistics of every registered zone.
    unsafe { libc::malloc_zone_statistics(std::ptr::null_mut(), &mut stats) };
    Some(stats.size_in_use as u64)
}

// `mallinfo2` arrived in glibc 2.33 and the Linux builds run on glibc 2.28, so
// it is looked up at run time rather than linked.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn heap_in_use() -> Option<u64> {
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"mallinfo2".as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    let mallinfo2: unsafe extern "C" fn() -> libc::mallinfo2 = unsafe { std::mem::transmute(symbol) };
    let info = unsafe { mallinfo2() };
    Some((info.uordblks + info.hblkhd) as u64)
}

#[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
fn heap_in_use() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_row_names_the_size_and_offers_compact_only_outside_fullscreen() {
        assert_eq!(
            row(2_700_000_000, false),
            "Critical memory usage (2.5GB) \u{b7} restart and resume with mikmik --continue, or run /compact"
        );
        assert_eq!(row(CRITICAL_BYTES, true), "Critical memory usage (2.5GB) \u{b7} restart and resume with mikmik --continue");
    }

    #[test]
    fn the_allocator_reports_the_bytes_this_process_holds() {
        let before = heap_in_use();
        let block = vec![1u8; 64 << 20];
        let during = heap_in_use();
        std::hint::black_box(&block);
        if let (Some(before), Some(during)) = (before, during) {
            assert!(during >= before + (32 << 20), "{before} -> {during}");
        }
    }
}
