use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

struct Write {
    before: Option<String>,
    theirs: Option<String>,
}

static WRITES: LazyLock<Mutex<HashMap<String, Write>>> = LazyLock::new(Default::default);

fn writes() -> std::sync::MutexGuard<'static, HashMap<String, Write>> {
    WRITES.lock().unwrap_or_else(|error| error.into_inner())
}

fn current(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

fn stands(name: &str, write: &Write) -> bool {
    current(name) == write.theirs
}

pub(super) fn written_by_plugin(name: &str, write: impl FnOnce()) {
    let before = {
        let mut writes = writes();
        if writes.get(name).is_some_and(|record| !stands(name, record)) {
            writes.remove(name);
        }
        writes.get(name).map_or_else(|| current(name), |record| record.before.clone())
    };
    write();
    writes().insert(name.to_string(), Write { before, theirs: current(name) });
}

pub(super) fn written_by_person(name: &str, write: impl FnOnce()) {
    write();
    writes().remove(name);
}

pub(crate) fn persons_var(name: &str) -> Option<String> {
    let writes = writes();
    match writes.get(name) {
        Some(record) if stands(name, record) => record.before.clone(),
        _ => current(name),
    }
}
