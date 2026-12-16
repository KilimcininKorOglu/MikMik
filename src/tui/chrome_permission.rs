use serde_json::Value;
use bun_width::StringWidth;

use super::permission_dialog::{Body, Choice, Dialog, Effect, Request, Seg};
use crate::agent::PermissionUpdate;
use crate::chrome::permission::{self, Prompt, Target};

fn plain(text: impl Into<String>) -> Seg {
    Seg { text: text.into(), bold: false, dim: false }
}

fn bold(text: impl Into<String>) -> Seg {
    Seg { text: text.into(), bold: true, dim: false }
}

const URL_CAP: usize = 200_000;
const WITHHELD: &str = "(value cannot be shown in full \u{2014} approval withheld; one-time options only)";

fn grant_notice(host: &str, model: &str) -> String {
    let lead = format!("{host} is allowed, but Claude asks before actions like this because they can only be approved automatically when auto mode is available, and");
    match crate::tui::auto_gate::closed_reason(model) {
        Some("auto mode disabled by settings") => format!("{lead} auto mode is turned off by the disableAutoMode setting in your settings files. Remove it and restart Claude Code to change this."),
        Some("auto mode unavailable for this model") => format!("{lead} {} doesn't support auto mode. Switch models with /model to change this.", crate::model::display(model).unwrap_or_else(|| model.to_string())),
        _ => format!("{lead} auto mode isn't available in this session. Restart Claude Code to check again."),
    }
}

fn page_of(input: &Value) -> Option<Target> {
    let url = reqwest::Url::parse(input.get("url")?.as_str()?).ok()?;
    let host = url.host_str().filter(|host| !host.is_empty())?;
    let host = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    Some(Target { host, url: url.as_str().to_string() })
}

pub(super) fn dialog(request: &Request) -> Dialog {
    let prompt = permission::prompt_for(request.tool, request.input).unwrap_or_else(|| Prompt {
        verb: permission::verb_phrase(request.tool, request.input),
        chrome: None,
        domain_allowed: false,
        classifier_unavailable: false,
        reason: permission::AskReason::Other(String::new()),
    });
    let chrome = prompt.chrome.clone().or_else(|| page_of(request.input));
    let title = match &chrome {
        Some(page) => format!("Claude in Chrome wants to {} on {}", prompt.verb, page.host),
        None => format!("Claude in Chrome wants to {}", prompt.verb),
    };
    let withheld = chrome.as_ref().is_some_and(|page| page.url.encode_utf16().count() > URL_CAP);
    let url = chrome.as_ref().map(|page| {
        if withheld {
            (WITHHELD.to_string(), false)
        } else {
            (page.url.replace('\t', " "), page.url.contains('\n') || page.url.width() > 80)
        }
    });
    let managed_only = crate::permissions::managed_permission_rules_only(&crate::config::settings_sources());
    let offers_site = !withheld
        && !prompt.domain_allowed
        && !managed_only
        && chrome.as_ref().is_some_and(|page| !page.host.contains('*'));
    let notice = chrome
        .as_ref()
        .filter(|_| prompt.classifier_unavailable)
        .map(|page| grant_notice(&page.host, request.model));
    let mut choices = vec![Choice { label: vec![plain("Allow")], note: None, effect: Effect::Once, amend: None }];
    if let Some(page) = chrome.as_ref().filter(|_| offers_site) {
        choices.push(Choice {
            label: vec![plain("Allow all actions on "), bold(page.host.clone()), plain(" for this session")],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::AddRules {
                behavior: crate::permissions::Decision::Allow,
                rules: vec![format!("{}({})", permission::DOMAIN_TOOL, page.host)],
                persist: false,
            }]),
            amend: None,
        });
    }
    choices.push(Choice { label: vec![plain("Deny "), bold("(esc)")], note: None, effect: Effect::Reject, amend: None });
    Dialog {
        title,
        framed_margins: false,
        subtitle: None,
        body: Body::Chrome { notice, url },
        reason: None,
        warning: None,
        question: Vec::new(),
        choices,
        footer: false,
        cycle_choice: None,
    }
}
