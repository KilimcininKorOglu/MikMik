use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

const FLUSH_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

static PENDING: Mutex<Vec<(String, u64, i64)>> = Mutex::new(Vec::new());
static TIMER: AtomicBool = AtomicBool::new(false);

pub(crate) fn seed(ids: &[String]) {
    crate::config::merge_plugin_seed(ids, chrono::Utc::now().timestamp_millis());
}

pub(crate) fn record(id: &str) {
    let now = chrono::Utc::now().timestamp_millis();
    {
        let mut pending = PENDING.lock();
        match pending.iter_mut().find(|(known, _, _)| known == id) {
            Some(entry) => {
                entry.1 += 1;
                entry.2 = now;
            }
            None => pending.push((id.to_string(), 1, now)),
        }
    }
    if !TIMER.swap(true, Ordering::SeqCst) {
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async {
                    tokio::time::sleep(FLUSH_DELAY).await;
                    flush();
                });
            }
            Err(_) => TIMER.store(false, Ordering::SeqCst),
        }
    }
}

pub(crate) fn record_file(cwd: &std::path::Path, path: &std::path::Path) {
    if let Some(id) = crate::skills::plugin_id_of(cwd, path) {
        record(&id);
    }
}

pub(crate) fn flush() {
    TIMER.store(false, Ordering::SeqCst);
    let uses = std::mem::take(&mut *PENDING.lock());
    crate::config::merge_plugin_usage(&uses);
}
