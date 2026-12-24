pub mod activity;
pub mod api;
pub mod attachments;
pub mod commands;
pub mod dialog;
pub mod endpoint;
pub mod fork;
pub mod owner_pin;
pub mod permission_forward;
pub mod proxy;
pub mod recovery;
pub mod relay_rules;
pub mod relay_view;
pub mod repl;
pub mod sdk_bridge;
pub mod settings_binding;
pub mod standalone;
pub mod teleport;
pub mod teleport_stash;
pub mod trust_dialog;
pub mod worker;

pub fn host_name() -> String {
    crate::platform::hostname().unwrap_or_default()
}

fn slug(value: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in value.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(ch);
        } else {
            dash = true;
        }
    }
    out
}

pub fn default_session_title() -> String {
    let prefix = crate::runtime_env::var("CLAUDE_REMOTE_CONTROL_SESSION_NAME_PREFIX")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(host_name);
    let base = Some(slug(&prefix)).filter(|value| !value.is_empty()).unwrap_or_else(|| "remote-control".into());
    format!("{base}-{}", crate::tools::worktree::short_word_slug())
}

pub fn session_start_title(kind: Option<&str>, epoch: Option<i64>, title: &str) -> Option<serde_json::Value> {
    (kind == Some("bridge") && epoch == Some(1)).then(|| {
        serde_json::json!({
            "type": "system",
            "subtype": "session_title_changed",
            "title": crate::session_title::clean(title),
            "given_by": "session_start",
        })
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_remote_control_sessions_first_start_announces_its_hook_title() {
        let frame = super::session_start_title(Some("bridge"), Some(1), "  Deploy fix ").unwrap();
        assert_eq!(frame["given_by"], "session_start");
        assert_eq!(frame["title"], "Deploy fix");
        assert_eq!(super::standalone::name_given(&frame.to_string()), Some(("Deploy fix".to_string(), true)));
        assert!(super::session_start_title(Some("bridge"), Some(2), "Deploy fix").is_none());
        assert!(super::session_start_title(None, Some(1), "Deploy fix").is_none());
        assert!(super::standalone::name_given(r#"{"type":"system","subtype":"session_title_changed","title":"x"}"#).is_none());
    }
}
