mod client;
pub(crate) mod config;
pub(crate) mod diagnostics;
mod manager;
mod server;
pub(crate) mod uri;

use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub(crate) use manager::Manager;
pub(crate) use server::take_stream_notices;
pub(crate) use server::{note_session_folders, SessionFolders};

use crate::skills::{debug_log_at, debug_log_line};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    NotStarted,
    Pending,
    Success,
    Failed(String),
}

struct Slot {
    manager: Option<Arc<Manager>>,
    status: Status,
    generation: u64,
    cwd: Option<PathBuf>,
    deferred: bool,
    loading: Option<tokio::sync::watch::Receiver<bool>>,
}

static SLOT: Mutex<Slot> = Mutex::new(Slot { manager: None, status: Status::NotStarted, generation: 0, cwd: None, deferred: false, loading: None });
static EVER_CONNECTED: AtomicBool = AtomicBool::new(false);
static RUNTIME: std::sync::LazyLock<tokio::runtime::Handle> = std::sync::LazyLock::new(tokio::runtime::Handle::current);

pub(crate) fn deferred_to_remote_host() -> bool {
    let remote = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
        || crate::runtime_env::var("CLAUDE_CODE_REMOTE_SESSION_ID").is_ok_and(|value| !value.is_empty())
        || crate::runtime_env::var("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").is_ok_and(|value| !value.is_empty());
    if !remote {
        return false;
    }
    let deferred = crate::config::growthbook_feature("tengu_moonlit_panda") == Some(serde_json::Value::Bool(true));
    debug_log_line(&format!("[LSP MANAGER] Remote session: tengu_moonlit_panda={deferred}"));
    deferred
}

pub(crate) fn initialize(cwd: &Path) {
    if crate::config::safe_mode() || crate::config::bare_session() {
        return;
    }
    if deferred_to_remote_host() {
        let mut slot = SLOT.lock();
        slot.cwd = Some(cwd.to_path_buf());
        slot.deferred = true;
        slot.generation += 1;
        EVER_CONNECTED.store(false, Ordering::SeqCst);
        return;
    }
    let mut slot = SLOT.lock();
    slot.deferred = false;
    debug_log_line("[LSP MANAGER] initializeLspServerManager() called");
    if matches!(slot.status, Status::Pending | Status::Success) {
        debug_log_line("[LSP MANAGER] Already initialized or initializing, skipping");
        return;
    }
    slot.cwd = Some(cwd.to_path_buf());
    slot.manager = None;
    slot.status = Status::Pending;
    debug_log_line("[LSP MANAGER] Created manager instance, state=pending");
    slot.generation += 1;
    let generation = slot.generation;
    debug_log_line(&format!("[LSP MANAGER] Starting async initialization (generation {generation})"));
    let (settled, loading) = tokio::sync::watch::channel(false);
    slot.loading = Some(loading);
    let cwd = cwd.to_path_buf();
    RUNTIME.spawn(async move {
        let loaded = tokio::task::spawn_blocking(move || config::load(&cwd)).await;
        settle(generation, loaded.map_err(|error| error.to_string()));
        let _ = settled.send(true);
    });
}

fn settle(generation: u64, loaded: Result<config::Loaded, String>) {
    let mut slot = SLOT.lock();
    if slot.generation != generation {
        return;
    }
    match loaded {
        Ok(loaded) => {
            let load_failed = loaded.load_failed;
            let manager = Arc::new(Manager::new(loaded));
            slot.status = Status::Success;
            debug_log_line("LSP server manager initialized successfully");
            diagnostics::listen(&manager);
            if manager.servers().is_empty() && !load_failed {
                EVER_CONNECTED.store(false, Ordering::SeqCst);
            }
            slot.manager = Some(manager);
        }
        Err(error) => {
            slot.status = Status::Failed(error.clone());
            slot.manager = None;
            debug_log_line(&format!("Failed to initialize LSP server manager: {error}"));
        }
    }
}

pub(crate) fn reinitialize() {
    let (cwd, old) = {
        let mut slot = SLOT.lock();
        let Some(cwd) = slot.cwd.clone() else { return };
        if slot.status == Status::NotStarted && !slot.deferred {
            return;
        }
        debug_log_line("[LSP MANAGER] reinitializeLspServerManager() called");
        let old = slot.manager.take();
        slot.status = Status::NotStarted;
        (cwd, old)
    };
    if let Some(old) = old {
        RUNTIME.spawn(async move {
            if let Err(error) = old.shutdown().await {
                debug_log_line(&format!("[LSP MANAGER] old instance shutdown during reinit failed: {error}"));
            }
        });
    }
    initialize(&cwd);
}

pub(crate) fn get() -> Option<Arc<Manager>> {
    SLOT.lock().manager.clone()
}

pub(crate) fn status() -> Status {
    SLOT.lock().status.clone()
}

pub(crate) async fn wait_for_initialization() {
    let loading = {
        let slot = SLOT.lock();
        if slot.status != Status::Pending {
            return;
        }
        slot.loading.clone()
    };
    if let Some(mut loading) = loading {
        let _ = loading.wait_for(|settled| *settled).await;
    }
}

fn connected() -> bool {
    get().is_some_and(|manager| manager.servers().values().any(|server| server.state() != server::State::Error))
}

pub(crate) fn has_ever_connected() -> bool {
    if !EVER_CONNECTED.load(Ordering::SeqCst) && connected() {
        EVER_CONNECTED.store(true, Ordering::SeqCst);
    }
    EVER_CONNECTED.load(Ordering::SeqCst)
}

pub(crate) fn notify_written(path: &Path, content: &str) {
    let Some(manager) = get() else { return };
    let path = path.to_string_lossy().into_owned();
    diagnostics::clear_delivered_for_file(&path);
    diagnostics::clear_pending_for_file(&path);
    let save = manager.is_file_open(&path);
    let content = content.to_string();
    tokio::spawn(async move {
        if let Err(error) = manager.change_file(&path, &content).await {
            debug_log_at("ERROR", &format!("LSP: Failed to notify server of file change for {path}: {error}"));
        }
        if save {
            if let Err(error) = manager.save_file(&path).await {
                debug_log_at("ERROR", &format!("LSP: Failed to notify server of file save for {path}: {error}"));
            }
        }
    });
}

pub(crate) async fn shutdown() {
    let manager = {
        let mut slot = SLOT.lock();
        if slot.manager.is_none() && slot.status != Status::Pending {
            slot.deferred = false;
            return;
        }
        slot.status = Status::NotStarted;
        slot.cwd = None;
        slot.loading = None;
        slot.generation += 1;
        slot.manager.take()
    };
    let result = match manager {
        Some(manager) => manager.shutdown().await,
        None => Ok(()),
    };
    match result {
        Ok(()) => debug_log_line("LSP server manager shut down successfully"),
        Err(error) => debug_log_at("ERROR", &format!("Failed to shutdown LSP server manager: {error}")),
    }
}
