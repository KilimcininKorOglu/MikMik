use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};

use super::App;
use crate::mods::LoadRequest;

const INTERRUPTED: &str = "interrupted before the conversation was swapped";

const HELD: &str = "a turn, a dialog or another machine holds the conversation; it is swapped between turns";

type Asked = (LoadRequest, tokio::sync::oneshot::Sender<Result<Value, String>>);

static ASKED: Mutex<Vec<Asked>> = Mutex::new(Vec::new());

fn asked() -> MutexGuard<'static, Vec<Asked>> {
    ASKED.lock().unwrap_or_else(|error| error.into_inner())
}

pub(super) fn bind() {
    crate::mods::bind_session_loader(Some(Arc::new(|request: LoadRequest| -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>> {
        Box::pin(async move {
            let (reply, answer) = tokio::sync::oneshot::channel();
            asked().push((request, reply));
            answer.await.unwrap_or_else(|_| Ok(json!({ "skip": INTERRUPTED })))
        })
    })));
}

pub(super) fn unbind() {
    crate::mods::bind_session_loader(None);
    asked().clear();
}

pub(super) async fn heard() -> bool {
    !crate::mods::hooked("session.load").await.is_empty()
}

pub(super) fn veto(ran: bool, made: Result<String, String>) -> Option<String> {
    if ran {
        None
    } else {
        made.err()
    }
}

fn is_prompt(row: &Value) -> bool {
    !crate::checkpoints::rewind_points(std::slice::from_ref(row)).is_empty()
}

fn cut_of(rows: &[Value], handles: &[Value]) -> Option<String> {
    crate::mods::rows::rewind_point(rows, handles, is_prompt)
        .and_then(|(_, at)| at)
        .and_then(|row| row.get("uuid").and_then(Value::as_str).map(str::to_string))
}

fn resumed_id(cwd: &std::path::Path, typed: &str) -> String {
    if let Ok(id) = uuid::Uuid::parse_str(typed) {
        return id.to_string();
    }
    crate::session::list_sessions(cwd)
        .into_iter()
        .find(|session| session.id == typed || session.title.as_deref() == Some(typed))
        .map_or_else(|| typed.to_string(), |session| session.id)
}

impl App {
    pub(super) fn conversation_rows(&self) -> Vec<Value> {
        self.transcript_path().map(|path| crate::mods::rows::conversation_rows(&path)).unwrap_or_default()
    }

    fn transcript_path(&self) -> Option<std::path::PathBuf> {
        self.rt.session.lock().ok().and_then(|guard| guard.as_ref().map(|session| session.path.clone()))
    }

    pub(super) async fn clear_unless_vetoed(&mut self) -> Option<String> {
        let mut ran = false;
        let made = {
            let (app, ran) = (&mut *self, &mut ran);
            crate::mods::session_load(None, Some(&[][..]), &[], move || async move {
                *ran = true;
                app.clear_now().await
            })
            .await
        };
        veto(ran, made)
    }

    pub(super) async fn resume_or_open(&mut self, typed: &str, title: Option<String>) {
        let id = resumed_id(&self.cwd, typed);
        let Some(job) = crate::bg::background_holder(&id) else {
            return self.resume_unless_vetoed(typed).await;
        };
        let title = title.or_else(|| {
            crate::session::list_sessions(&self.cwd).into_iter().find(|session| session.id == id).and_then(|session| session.title)
        });
        let kind = crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").ok();
        let reason = match openable(job.as_deref(), kind.as_deref(), super::background::agent_view_disabled()) {
            Some(job) if self.request_attach(job).await => {
                crate::skills::debug_log_line("resume_live_background_open entrypoint=slash_command");
                self.push_system(format!(
                    "Opening {}, running in the background ({job})",
                    crate::bg::quoted_title(title.as_deref().unwrap_or_default())
                ));
                return;
            }
            Some(_) => "attach_refused",
            None => "not_openable",
        };
        crate::skills::debug_log_line(&format!("resume_live_background_open reason={reason}"));
        self.items.push(super::UiItem::CommandResult(crate::bg::held_refusal_in_session(title.as_deref(), job.as_deref())));
    }

    pub(super) async fn resume_unless_vetoed(&mut self, typed: &str) {
        let id = if heard().await { resumed_id(&self.cwd, typed) } else { typed.to_string() };
        let mut ran = false;
        let made = {
            let (app, ran) = (&mut *self, &mut ran);
            crate::mods::session_load(Some(&id), None, &[], move || async move {
                *ran = true;
                app.resume_session(typed).map(|()| app.session_id.clone())
            })
            .await
        };
        if let Some(reason) = veto(ran, made) {
            self.push_system(format!("Not resumed \u{b7} {reason}"));
        }
    }

    pub(super) async fn service_session_loads(&mut self) {
        let waiting = std::mem::take(&mut *asked());
        for (request, reply) in waiting {
            super::frame_clock::changed();
            let made = self.load_for_plugin(request).await;
            let _ = reply.send(made);
        }
    }

    async fn load_for_plugin(&mut self, request: LoadRequest) -> Result<Value, String> {
        let LoadRequest { args, plugin, notes } = request;
        if self.streaming || self.agent.is_some() || self.dialog_active() || self.remote_attached() {
            return Err(HELD.into());
        }
        let id = args.get("id").and_then(Value::as_str).map(str::to_string);
        let mut failed: Option<String> = None;
        let made = match args.get("messages").and_then(Value::as_array) {
            None => {
                let id = id
                    .as_deref()
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                    .map(|id| id.to_string())
                    .filter(|id| crate::config::project_dir(&self.cwd).join(format!("{id}.jsonl")).is_file())
                    .ok_or("no session of that id is saved for this project")?;
                let (app, failed, target) = (&mut *self, &mut failed, id.clone());
                crate::mods::session_load(Some(&id), None, &notes, move || async move {
                    match app.resume_session(&target) {
                        Ok(()) => Ok(app.session_id.clone()),
                        Err(text) => {
                            *failed = Some(text);
                            Err("the swap failed".into())
                        }
                    }
                })
                .await
            }
            Some(messages) => {
                let handles: Vec<Value> = messages.iter().filter(|row| row.get("handle").is_some_and(|handle| !handle.is_null())).cloned().collect();
                if id.is_none() && handles.is_empty() {
                    let (app, failed) = (&mut *self, &mut failed);
                    crate::mods::session_load(None, Some(&[][..]), &notes, move || async move {
                        match app.clear_now().await {
                            Ok(id) => {
                                app.push_notice(format!("{plugin}: cleared the conversation"));
                                Ok(id)
                            }
                            Err(text) => {
                                *failed = Some(text);
                                Err("the swap failed".into())
                            }
                        }
                    })
                    .await
                } else {
                    if id.as_deref().is_some_and(|id| id != self.session_id) {
                        return Err("messages rewind the running session: load { id } first".into());
                    }
                    if handles.is_empty() {
                        return Err("a rewind keeps a row; to keep none, leave id out".into());
                    }
                    if crate::compact::ended::is_ended() {
                        return Err("MikMik ended this conversation, so it is neither branched nor rewound".into());
                    }
                    let rows = self.conversation_rows();
                    let Some((kept, at)) = crate::mods::rows::rewind_point(&rows, &handles, is_prompt) else {
                        return Err("the rows with a handle are not this conversation's first rows, unchanged and ending ahead of a prompt; read them again with $.session.messages({ id })".into());
                    };
                    let at = at.and_then(|row| row.get("uuid").and_then(Value::as_str).map(str::to_string));
                    let branches = id.is_none();
                    let (app, failed) = (&mut *self, &mut failed);
                    crate::mods::session_load(id.as_deref(), Some(&kept[..]), &notes, move || async move {
                        if cut_of(&app.conversation_rows(), &handles) != at {
                            return Err("the conversation changed before it could be swapped".into());
                        }
                        let mut said = "rewound the conversation".to_string();
                        if branches {
                            said = app.branch_now("")?;
                            if cut_of(&app.conversation_rows(), &handles) != at {
                                app.push_notice(format!("{plugin}: {said}"));
                                *failed = Some("branched whole, and could not be cut".into());
                                return Err("the swap failed".into());
                            }
                        }
                        if let Some(uuid) = &at {
                            if let Err(error) = app.rewind_conversation(uuid) {
                                *failed = Some(error.to_string());
                                return Err("the swap failed".into());
                            }
                        }
                        if branches || at.is_some() {
                            app.push_notice(format!("{plugin}: {said}"));
                        }
                        Ok(app.session_id.clone())
                    })
                    .await
                }
            }
        };
        match (failed, made) {
            (Some(error), _) => Err(error),
            (None, Ok(id)) => Ok(json!({ "id": id })),
            (None, Err(reason)) => Ok(json!({ "skip": reason })),
        }
    }
}

fn openable<'a>(job: Option<&'a str>, session_kind: Option<&str>, agent_view_disabled: bool) -> Option<&'a str> {
    let service_run = matches!(session_kind, Some("bg" | "daemon" | "daemon-worker"));
    job.filter(|_| !service_run && !agent_view_disabled)
}

#[cfg(test)]
mod held_tests {
    use super::openable;

    #[test]
    fn only_a_foreground_session_with_the_agents_view_opens_the_holder() {
        assert_eq!(openable(Some("ab12cd34"), None, false), Some("ab12cd34"));
        assert_eq!(openable(Some("ab12cd34"), Some("interactive"), false), Some("ab12cd34"));
        assert_eq!(openable(Some("ab12cd34"), Some("bg"), false), None, "a background session never opens another");
        assert_eq!(openable(Some("ab12cd34"), Some("daemon-worker"), false), None);
        assert_eq!(openable(Some("ab12cd34"), None, true), None, "disableAgentView leaves the refusal");
        assert_eq!(openable(None, None, false), None, "a holder whose job no longer names the conversation");
    }
}
