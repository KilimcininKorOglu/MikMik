pub(crate) fn settings_url() -> Option<String> {
    super::held().map(|auth| format!("{}/managed/settings", auth.url))
}

pub(crate) fn authorization() -> Option<(String, Option<String>)> {
    let auth = super::held()?;
    let pin = if auth.pinned() { super::storage::pinned_fingerprint(&super::address::hostname(&auth.url)).ok().flatten() } else { None };
    Some((format!("Bearer {}", auth.jwt), pin))
}

pub(crate) const REQUIRED_UNLOADED: &str = "Your organization requires remote managed settings to load, but they could not be loaded.";

pub(crate) fn network_advice(certificate_error: bool) -> &'static str {
    if certificate_error {
        "Could not verify the gateway's TLS certificate. Check your connection, and join your organization's network if the gateway needs it."
    } else {
        "Check your connection, and join your organization's network if the gateway needs it. If it still fails, try again in a few minutes."
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Failure {
    Unauthorized,
    Forbidden,
    RuledEmpty { rulings: String },
    Other { certificate_error: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Exit {
    pub ended_session: bool,
    pub forbidden: bool,
    pub message: String,
    pub reason: &'static str,
}

pub(crate) fn exit(url: &str, failure: &Failure, runner: bool, required: bool) -> Exit {
    let shown = super::address::shown(url);
    match failure {
        Failure::Unauthorized => Exit {
            ended_session: true,
            forbidden: false,
            message: format!(
                "Cloud gateway {shown} no longer accepts this session. {}",
                if runner { "Run `claude` in a terminal where this session runs, then sign in again with /login." } else { "Start `claude` and sign in again with /login." }
            ),
            reason: "gateway_signin_required",
        },
        Failure::Forbidden => Exit {
            ended_session: false,
            forbidden: true,
            message: format!(
                "Cloud gateway {shown} refused managed settings for this account (403): Claude Code may not be enabled for your organization. {}",
                if runner {
                    "Contact your admin. To use a different account, run `claude auth logout` in a terminal where this session runs, then start `claude` and sign in with /login."
                } else {
                    "Contact your administrator; to sign in with a different account, run `claude auth logout` first, then start `claude` and sign in."
                }
            ),
            reason: "gateway_access_denied",
        },
        Failure::RuledEmpty { rulings } => Exit {
            ended_session: false,
            forbidden: false,
            message: format!("Couldn't load settings from Cloud gateway {shown}. None of the settings it served could be applied as written{rulings}; ask your administrator to fix them."),
            reason: "remote_settings_required_unavailable",
        },
        Failure::Other { certificate_error } => {
            let advice = if runner {
                "You can check your network connection or contact your admin."
            } else if required {
                network_advice(*certificate_error)
            } else {
                "Check your network connection, or run `claude auth login` to re-authenticate."
            };
            Exit { ended_session: false, forbidden: false, message: format!("Couldn't load settings from Cloud gateway {shown}. {advice}"), reason: "remote_settings_required_unavailable" }
        }
    }
}
