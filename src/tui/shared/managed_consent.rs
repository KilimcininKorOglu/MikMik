//! The question whether the organization's settings apply.

use serde_json::{Map, Value};

use crate::programs::screen;

pub type Doc = Map<String, Value>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
    Approved,
    Rejected,
    Unanswered,
    Superseded,
    NoSurface,
}

pub fn exit_rejected() -> ! {
    (screen().consent_exit_rejected)()
}

pub async fn ask(settings: &Doc, baseline: Option<&Doc>) -> Answer {
    (screen().consent_ask)(settings, baseline).await
}

pub fn session_rejected() -> bool {
    (screen().consent_session_rejected)()
}
