use super::{command, debug, exec, Created, Env, PaneError, Output, DEFAULT_TIMEOUT};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub const SWARM_SESSION: &str = "claude-swarm";
pub const SWARM_WINDOW: &str = "swarm-view";
const PLACEHOLDER: &str = "cat";

fn split_failed(stderr: &str) -> String {
    let base = format!("Failed to create teammate pane: {stderr}");
    let lower = stderr.to_lowercase();
    if lower.contains("no space") || lower.contains("too small") {
        format!("{base} \u{2014} no room for another tmux split. Spawn fewer concurrent teammates, enlarge your terminal if running inside tmux, or switch to in-process teammates via /config.")
    } else {
        base
    }
}

fn lines(text: &str) -> Vec<String> {
    text.trim().split('\n').filter(|line| !line.is_empty()).map(str::to_string).collect()
}

fn words(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

pub(crate) fn bash_or_zsh(path: &str) -> bool {
    path.starts_with('/') && (path.ends_with("/bash") || path.ends_with("/zsh"))
}

pub struct Tmux {
    program: String,
    socket: Option<String>,
    pane: Option<String>,
    inside: bool,
    team_socket: String,
    leader_window: Mutex<Option<String>>,
    first_external_used: AtomicBool,
    lock: tokio::sync::Mutex<()>,
}

impl Tmux {
    pub fn new(program: &str, env: &Env) -> Tmux {
        let socket = env.tmux.as_deref().map(|value| value.split(',').next().unwrap_or(value).to_string()).filter(|socket| !socket.is_empty());
        Tmux {
            program: program.to_string(),
            socket,
            pane: env.tmux_pane.clone(),
            inside: env.tmux.is_some(),
            team_socket: format!("claude-swarm-{}", std::process::id()),
            leader_window: Mutex::new(None),
            first_external_used: AtomicBool::new(false),
            lock: tokio::sync::Mutex::new(()),
        }
    }

    fn prefix(&self, external: bool) -> Vec<String> {
        if external {
            vec!["-L".into(), self.team_socket.clone()]
        } else if let Some(socket) = &self.socket {
            vec!["-S".into(), socket.clone()]
        } else {
            Vec::new()
        }
    }

    async fn run(&self, external: bool, args: Vec<String>) -> Output {
        let mut argv = self.prefix(external);
        argv.extend(args);
        exec(&self.program, &argv, DEFAULT_TIMEOUT).await
    }

    async fn leader(&self, args: &[&str]) -> Output {
        self.run(false, words(args)).await
    }

    async fn team(&self, args: &[&str]) -> Output {
        self.run(true, words(args)).await
    }

    async fn on(&self, external: bool, args: &[&str]) -> Output {
        self.run(external, words(args)).await
    }

    pub async fn version_ok(&self) -> bool {
        exec(&self.program, &["-V".to_string()], DEFAULT_TIMEOUT).await.code == 0
    }

    pub async fn create_teammate_pane(&self, name: &str, color: &str) -> Result<Created, PaneError> {
        let _held = self.lock.lock().await;
        if self.inside {
            self.create_with_leader(name, color).await
        } else {
            self.create_external(name, color).await
        }
    }

    pub async fn send_command(&self, pane: &str, text: &str, external: bool) -> Result<(), PaneError> {
        super::refuse_control(text)?;
        let prefix = self.prefix(external);
        self.respawn(&prefix, pane, text).await
    }

    async fn respawn(&self, prefix: &[String], pane: &str, text: &str) -> Result<(), PaneError> {
        let with = |rest: &[&str]| {
            let mut argv = prefix.to_vec();
            argv.extend(words(rest));
            argv
        };
        exec(&self.program, &with(&["set-option", "-p", "-t", pane, "remain-on-exit", "failed"]), DEFAULT_TIMEOUT).await;
        let shell = if command::needs_shell(text) { self.default_shell(prefix, pane).await } else { None };
        let mut argv = with(&["respawn-pane", "-k", "-t", pane, "--"]);
        argv.extend(command::respawn_argv(text, shell.as_deref()));
        let answer = exec(&self.program, &argv, DEFAULT_TIMEOUT).await;
        if answer.code != 0 {
            return Err(PaneError(format!("Failed to send command to pane {pane}: {}", answer.stderr)));
        }
        Ok(())
    }

    async fn default_shell(&self, prefix: &[String], pane: &str) -> Option<String> {
        let mut argv = prefix.to_vec();
        argv.extend(words(&["show-options", "-Av", "-t", pane, "default-shell"]));
        let answer = exec(&self.program, &argv, DEFAULT_TIMEOUT).await;
        let shell = answer.stdout.trim().to_string();
        (answer.code == 0 && bash_or_zsh(&shell) && crate::platform::access_x(std::path::Path::new(&shell))).then_some(shell)
    }

    pub async fn set_border_color(&self, pane: &str, color: &str, external: bool) {
        let tmux = super::tmux_color(color).unwrap_or("undefined");
        self.on(external, &["set-option", "-p", "-t", pane, "window-style", &format!("bg=default,fg={tmux}")]).await;
        self.on(external, &["set-option", "-p", "-t", pane, "pane-border-style", &format!("fg={tmux}")]).await;
        self.on(external, &["set-option", "-p", "-t", pane, "pane-active-border-style", &format!("fg={tmux}")]).await;
    }

    pub async fn set_title(&self, pane: &str, name: &str, color: &str, external: bool) {
        let tmux = super::tmux_color(color).unwrap_or("undefined");
        self.on(external, &["select-pane", "-t", pane, "-T", name]).await;
        self.on(external, &["set-option", "-p", "-t", pane, "pane-border-format", &format!("#[fg={tmux},bold] #{{pane_title}} #[default]")]).await;
    }

    pub async fn enable_border_status(&self, window: Option<&str>, external: bool) {
        let target = match window {
            Some(window) if !window.is_empty() => Some(window.to_string()),
            _ => self.current_window().await,
        };
        let Some(target) = target else { return };
        self.on(external, &["set-option", "-w", "-t", &target, "pane-border-status", "top"]).await;
    }

    pub async fn kill_pane(&self, pane: &str, external: bool) -> bool {
        self.on(external, &["kill-pane", "-t", pane]).await.code == 0
    }

    async fn current_pane(&self) -> Option<String> {
        if let Some(pane) = &self.pane {
            return Some(pane.clone());
        }
        let answer = self.leader(&["display-message", "-p", "#{pane_id}"]).await;
        if answer.code != 0 {
            debug(&format!("[TmuxBackend] Failed to get current pane ID (exit {}): {}", answer.code, answer.stderr));
            return None;
        }
        Some(answer.stdout.trim().to_string())
    }

    async fn current_window(&self) -> Option<String> {
        if let Some(window) = self.leader_window.lock().unwrap_or_else(|error| error.into_inner()).clone() {
            return Some(window);
        }
        let mut args = vec!["display-message"];
        if let Some(pane) = &self.pane {
            args.extend(["-t", pane.as_str()]);
        }
        args.extend(["-p", "#{window_id}"]);
        let answer = self.leader(&args).await;
        if answer.code != 0 {
            debug(&format!("[TmuxBackend] Failed to get current window target (exit {}): {}", answer.code, answer.stderr));
            return None;
        }
        let window = answer.stdout.trim().to_string();
        *self.leader_window.lock().unwrap_or_else(|error| error.into_inner()) = Some(window.clone());
        Some(window)
    }

    async fn pane_count(&self, window: &str, external: bool) -> Option<usize> {
        let answer = self.on(external, &["list-panes", "-t", window, "-F", "#{pane_id}"]).await;
        if answer.code != 0 {
            debug(&format!("[TmuxBackend] Failed to get pane count for {window} (exit {}): {}", answer.code, answer.stderr));
            let mut cached = self.leader_window.lock().unwrap_or_else(|error| error.into_inner());
            if cached.as_deref() == Some(window) {
                *cached = None;
            }
            return None;
        }
        Some(answer.stdout.trim().split('\n').filter(|line| !line.is_empty()).count())
    }

    async fn list_panes(&self, window: &str, external: bool) -> Vec<String> {
        lines(&self.on(external, &["list-panes", "-t", window, "-F", "#{pane_id}"]).await.stdout)
    }

    async fn external_session(&self) -> Result<(String, String), PaneError> {
        let window = format!("{SWARM_SESSION}:{SWARM_WINDOW}");
        if self.team(&["has-session", "-t", SWARM_SESSION]).await.code != 0 {
            let made = self.team(&["new-session", "-d", "-s", SWARM_SESSION, "-n", SWARM_WINDOW, "-P", "-F", "#{pane_id}", "--", PLACEHOLDER]).await;
            if made.code != 0 {
                let why = if made.stderr.is_empty() { "Unknown error".to_string() } else { made.stderr };
                return Err(PaneError(format!("Failed to create swarm session: {why}")));
            }
            let pane = made.stdout.trim().to_string();
            debug(&format!("[TmuxBackend] Created external swarm session with window {window}, pane {pane}"));
            self.first_external_used.store(false, Ordering::SeqCst);
            return Ok((window, pane));
        }
        let windows = lines(&self.team(&["list-windows", "-t", SWARM_SESSION, "-F", "#{window_name}"]).await.stdout);
        if windows.iter().any(|name| name == SWARM_WINDOW) {
            let pane = self.list_panes(&window, true).await.into_iter().next().unwrap_or_default();
            return Ok((window, pane));
        }
        let made = self.team(&["new-window", "-t", SWARM_SESSION, "-n", SWARM_WINDOW, "-P", "-F", "#{pane_id}", "--", PLACEHOLDER]).await;
        if made.code != 0 {
            let why = if made.stderr.is_empty() { "Unknown error".to_string() } else { made.stderr };
            return Err(PaneError(format!("Failed to create swarm-view window: {why}")));
        }
        self.first_external_used.store(false, Ordering::SeqCst);
        Ok((window, made.stdout.trim().to_string()))
    }

    fn split_target(panes: &[String]) -> (String, &'static str) {
        let count = panes.len();
        let vertical = count % 2 == 1;
        let middle = count.saturating_sub(1) / 2;
        let target = panes.get(middle).or_else(|| panes.last()).cloned().unwrap_or_default();
        (target, if vertical { "-v" } else { "-h" })
    }

    async fn create_with_leader(&self, name: &str, color: &str) -> Result<Created, PaneError> {
        let (Some(pane), Some(window)) = (self.current_pane().await, self.current_window().await) else {
            return Err(PaneError("Could not determine current tmux pane/window".into()));
        };
        let Some(count) = self.pane_count(&window, false).await else {
            return Err(PaneError("Could not determine pane count for current window".into()));
        };
        let first = count == 1;
        let made = if first {
            self.leader(&["split-window", "-d", "-t", &pane, "-h", "-l", "70%", "-P", "-F", "#{pane_id}", "--", PLACEHOLDER]).await
        } else {
            let teammates: Vec<String> = self.list_panes(&window, false).await.into_iter().skip(1).collect();
            let (target, direction) = Self::split_target(&teammates);
            self.leader(&["split-window", "-d", "-t", &target, direction, "-P", "-F", "#{pane_id}", "--", PLACEHOLDER]).await
        };
        if made.code != 0 {
            return Err(PaneError(split_failed(&made.stderr)));
        }
        let created = made.stdout.trim().to_string();
        debug(&format!("[TmuxBackend] Created teammate pane for {name}: {created}"));
        self.set_border_color(&created, color, false).await;
        self.set_title(&created, name, color, false).await;
        self.rebalance_with_leader(&window).await;
        Ok(Created { pane_id: created, is_first: first })
    }

    async fn create_external(&self, name: &str, color: &str) -> Result<Created, PaneError> {
        let (window, initial) = self.external_session().await?;
        let Some(count) = self.pane_count(&window, true).await else {
            return Err(PaneError("Could not determine pane count for swarm window".into()));
        };
        let first = !self.first_external_used.load(Ordering::SeqCst) && count == 1;
        let pane = if first {
            self.first_external_used.store(true, Ordering::SeqCst);
            debug(&format!("[TmuxBackend] Using initial pane for first teammate {name}: {initial}"));
            self.enable_border_status(Some(&window), true).await;
            initial
        } else {
            let panes = self.list_panes(&window, true).await;
            let (target, direction) = Self::split_target(&panes);
            let made = self.team(&["split-window", "-d", "-t", &target, direction, "-P", "-F", "#{pane_id}", "--", PLACEHOLDER]).await;
            if made.code != 0 {
                return Err(PaneError(split_failed(&made.stderr)));
            }
            let created = made.stdout.trim().to_string();
            debug(&format!("[TmuxBackend] Created teammate pane for {name}: {created}"));
            created
        };
        self.set_border_color(&pane, color, true).await;
        self.set_title(&pane, name, color, true).await;
        self.rebalance_tiled(&window).await;
        Ok(Created { pane_id: pane, is_first: first })
    }

    async fn rebalance_with_leader(&self, window: &str) {
        let panes = self.list_panes(window, false).await;
        if panes.len() <= 2 {
            return;
        }
        self.leader(&["select-layout", "-t", window, "main-vertical"]).await;
        self.leader(&["resize-pane", "-t", &panes[0], "-x", "30%"]).await;
        debug(&format!("[TmuxBackend] Rebalanced {} teammate panes with leader", panes.len() - 1));
    }

    async fn rebalance_tiled(&self, window: &str) {
        let panes = self.list_panes(window, true).await;
        if panes.len() <= 1 {
            return;
        }
        self.team(&["select-layout", "-t", window, "tiled"]).await;
        debug(&format!("[TmuxBackend] Rebalanced {} teammate panes with tiled layout", panes.len()));
    }
}
