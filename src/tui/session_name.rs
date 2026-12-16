use std::time::Instant;

use serde_json::Value;
use tokio::sync::mpsc;

use super::{notifications, App};
use crate::registry_names::{self, Moment, SETTLED_RECHECK};

pub(super) fn yielded_notice(contested: &str, name: &str) -> String {
    format!("Another live session on this machine goes by \"{contested}\", so this session is now \"{name}\". Use /rename to pick a different name.")
}

pub(super) struct Yielded {
    name: String,
    contested: String,
}

pub(super) struct NameClaims {
    sender: mpsc::UnboundedSender<Yielded>,
    receiver: mpsc::UnboundedReceiver<Yielded>,
}

impl NameClaims {
    pub(super) fn new() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        NameClaims { sender, receiver }
    }

    pub(super) fn claim_at_launch(&self, name: String) {
        let sender = self.sender.clone();
        tokio::spawn(async move {
            match registry_names::claim_unique(&name, Moment::Startup, None) {
                Some(taken) if registry_names::holds(&name) => {
                    crate::peer::rename_session_entry(&taken, "collision");
                    let _ = sender.send(Yielded { name: taken.clone(), contested: name.clone() });
                    recheck(sender, taken, name).await;
                }
                Some(_) => {}
                None => {
                    let base = name.clone();
                    recheck(sender, name, base).await;
                }
            }
        });
    }

    pub(super) fn recheck_later(&self, name: String, base: String) {
        tokio::spawn(recheck(self.sender.clone(), name, base));
    }

    fn take(&mut self) -> Option<Yielded> {
        self.receiver.try_recv().ok()
    }
}

async fn recheck(sender: mpsc::UnboundedSender<Yielded>, name: String, base: String) {
    tokio::time::sleep(SETTLED_RECHECK).await;
    if !registry_names::holds(&name) {
        return;
    }
    let Some(taken) = registry_names::claim_unique(&name, Moment::Recheck, Some(&base)) else { return };
    if !registry_names::holds(&name) {
        return;
    }
    crate::peer::rename_session_entry(&taken, "collision");
    let _ = sender.send(Yielded { name: taken, contested: name });
}

impl App {
    pub(super) fn service_name_claims(&mut self) {
        while let Some(yielded) = self.name_claims.take() {
            super::frame_clock::changed();
            self.adopt_yielded_name(yielded);
        }
    }

    fn adopt_yielded_name(&mut self, yielded: Yielded) {
        let Yielded { name, contested } = yielded;
        if !registry_names::holds(&name) {
            return;
        }
        let title = self.session_titles.custom.clone().or_else(|| self.title.clone());
        let title = title.map(|title| crate::session_title::clean(&title)).filter(|title| !title.is_empty());
        let follows = title.as_deref().is_none_or(|title| registry_names::same_name(title, &contested) || registry_names::same_name(title, &name));
        let notice = yielded_notice(&contested, &name);
        let on_disk = self.rt.session.lock().ok().and_then(|guard| guard.as_ref().map(|session| session.path.exists())).unwrap_or(false);
        if follows {
            if on_disk {
                if let Ok(mut guard) = self.rt.session.lock() {
                    if let Some(session) = guard.as_mut() {
                        session.set_custom_title_as(&name, "hook");
                    }
                }
                let previous = title.unwrap_or_else(|| contested.clone());
                let accepted = vec![previous, name.clone()];
                let mut extra = serde_json::Map::new();
                extra.insert("name".into(), Value::String(name.clone()));
                extra.insert("nameSource".into(), Value::String("collision".into()));
                crate::bg::sync_respawn_flag("--name", &["-n"], Some(&name), Some(&extra), Some(&accepted));
                crate::bg::sync_own_job_name(&name, "collision", Some(&accepted));
            }
            self.session_titles.custom = Some(name.clone());
            self.session_titles.agent_name = Some(name.clone());
            self.title = Some(name);
            self.sync_terminal_title();
        }
        if on_disk {
            let error = match self.rt.session.lock() {
                Ok(mut guard) => guard.as_mut().and_then(|session| session.record_informational(&notice, "notice").err().map(|error| error.to_string())),
                Err(error) => Some(error.to_string()),
            };
            if let Some(error) = error {
                crate::skills::debug_log_line(&format!("[session-name] could not record the rename notice: {error}"));
            }
            self.push_notice(notice);
        } else {
            let note = notifications::Notification::text("session-name-yielded", notice, Some(notifications::Tone::Warning), notifications::Priority::Immediate)
                .timeout(std::time::Duration::from_millis(15_000));
            self.notifications.add(note, Instant::now());
        }
    }
}
