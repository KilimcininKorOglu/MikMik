use super::{command, debug, exec, Created, Env, PaneError, Output, DEFAULT_TIMEOUT};
use std::sync::Mutex;

fn split_session(stdout: &str) -> String {
    let Some(at) = stdout.find("Created new pane:") else { return String::new() };
    let rest = &stdout[at + "Created new pane:".len()..];
    let rest = rest.trim_start_matches(|c: char| c.is_whitespace());
    let line = rest.split(['\n', '\r', '\u{2028}', '\u{2029}']).next().unwrap_or_default();
    line.trim().to_string()
}

struct State {
    sessions: Vec<String>,
    first_used: bool,
}

pub struct Iterm {
    command: Mutex<String>,
    leader: Option<String>,
    state: Mutex<State>,
    lock: tokio::sync::Mutex<()>,
}

impl Iterm {
    pub fn new(it2: &str, env: &Env) -> Iterm {
        let leader = env.iterm_session_id.as_deref().and_then(|id| id.find(':').map(|at| id[at + 1..].to_string()));
        Iterm {
            command: Mutex::new(it2.to_string()),
            leader,
            state: Mutex::new(State { sessions: Vec::new(), first_used: false }),
            lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn set_command(&self, it2: &str) {
        *self.command.lock().unwrap_or_else(|error| error.into_inner()) = it2.to_string();
    }

    async fn it2(&self, args: &[&str]) -> Output {
        let program = self.command.lock().unwrap_or_else(|error| error.into_inner()).clone();
        let argv: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        exec(&program, &argv, DEFAULT_TIMEOUT).await
    }

    pub async fn create_teammate_pane(&self, name: &str, color: &str) -> Result<Created, PaneError> {
        debug(&format!("[ITermBackend] createTeammatePaneInTeamView called for {name} with color {color}"));
        let _held = self.lock.lock().await;
        loop {
            let (first, last, count) = {
                let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                (!state.first_used, state.sessions.last().cloned(), state.sessions.len())
            };
            debug(&format!("[ITermBackend] Creating pane: isFirstTeammate={first}, existingPanes={count}"));
            let mut target: Option<String> = None;
            let args: Vec<String> = if first {
                match &self.leader {
                    Some(leader) => {
                        debug(&format!("[ITermBackend] First split from leader session: {leader}"));
                        vec!["session".into(), "split".into(), "-v".into(), "-s".into(), leader.clone()]
                    }
                    None => {
                        debug("[ITermBackend] First split from active session (no leader ID)");
                        vec!["session".into(), "split".into(), "-v".into()]
                    }
                }
            } else if let Some(last) = last {
                debug(&format!("[ITermBackend] Subsequent split from teammate session: {last}"));
                target = Some(last.clone());
                vec!["session".into(), "split".into(), "-s".into(), last]
            } else {
                debug("[ITermBackend] Subsequent split from active session (no teammate ID)");
                vec!["session".into(), "split".into()]
            };
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let split = self.it2(&refs).await;
            if split.code != 0 {
                if let Some(dead) = &target {
                    let listed = self.it2(&["session", "list"]).await;
                    if listed.code == 0 && !listed.stdout.contains(dead.as_str()) {
                        debug(&format!("[ITermBackend] Split failed targeting dead session {dead}, pruning and retrying: {}", split.stderr));
                        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                        state.sessions.retain(|session| session != dead);
                        if state.sessions.is_empty() {
                            state.first_used = false;
                        }
                        continue;
                    }
                }
                return Err(PaneError(format!("Failed to create iTerm2 split pane: {}", split.stderr)));
            }
            let session = split_session(&split.stdout);
            if session.is_empty() {
                return Err(PaneError(format!("Failed to parse session ID from split output: {}", split.stdout)));
            }
            debug(&format!("[ITermBackend] Created teammate pane for {name}: {session}"));
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if first {
                state.first_used = true;
            }
            state.sessions.push(session.clone());
            return Ok(Created { pane_id: session, is_first: first });
        }
    }

    pub async fn send_command(&self, pane: &str, text: &str) -> Result<(), PaneError> {
        super::refuse_control(text)?;
        let line = command::iterm_line(text);
        let mut clear = vec!["session", "send"];
        let mut run = vec!["session", "run"];
        if !pane.is_empty() {
            clear.extend(["-s", pane]);
            run.extend(["-s", pane]);
        }
        clear.push("\u{15}");
        run.push(&line);
        self.it2(&clear).await;
        let answer = self.it2(&run).await;
        if answer.code != 0 {
            return Err(PaneError(format!("Failed to send command to iTerm2 pane {pane}: {}", answer.stderr)));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn seed_for_test(&self, sessions: &[&str], first_used: bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.sessions = sessions.iter().map(|session| session.to_string()).collect();
        state.first_used = first_used;
    }

    pub async fn kill_pane(&self, pane: &str) -> bool {
        let answer = self.it2(&["session", "close", "-f", "-s", pane]).await;
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.sessions.retain(|session| session != pane);
        if state.sessions.is_empty() {
            state.first_used = false;
        }
        answer.code == 0
    }
}

#[cfg(test)]
mod split_tests {
    #[test]
    fn the_new_session_id_follows_created_new_pane() {
        assert_eq!(super::split_session("Created new pane: 8F1C-22\n"), "8F1C-22");
        assert_eq!(super::split_session("noise\nCreated new pane:   w0t1p2  \n"), "w0t1p2");
        assert_eq!(super::split_session("nothing"), "");
    }
}
