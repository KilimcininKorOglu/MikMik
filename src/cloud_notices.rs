use crate::env_registry::Getter;

const CLAUDE_AI: &str = "https://claude.ai";

const IN_CHAT: &str = "This command isn't available in a chat.";

fn session_id(get: Getter<'_>) -> Option<String> {
    let id = get("CLAUDE_CODE_REMOTE_SESSION_ID").filter(|id| !id.is_empty())?;
    if !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
        return None;
    }
    Some(id.strip_prefix("cse_").map_or_else(|| id.clone(), |rest| format!("session_{rest}")))
}

fn cloud_container(get: Getter<'_>) -> bool {
    crate::env_registry::env_bool_in(get, "CLAUDE_CODE_REMOTE") && get("CLAUDE_CODE_ENVIRONMENT_KIND").is_none()
}

struct Settings {
    project: bool,
    managed_rules_only: bool,
}

fn notice(name: &str, id: &str, get: Getter<'_>, settings: impl FnOnce() -> Settings) -> Option<String> {
    Some(match name {
        "teleport" => format!(
            "/teleport pulls a cloud session into a terminal on your own machine, so it can't run from inside this session. To continue this session locally, run claude --teleport {id} from a checkout of this repository. On claude.ai you can also choose Open in \u{2192} Terminal from the session menu, which copies that command."
        ),
        "session" => format!(
            "This session is already running as a cloud session: {CLAUDE_AI}/code/{id}. To continue it in your terminal, run claude --teleport {id} from a checkout of this repository."
        ),
        "remote-control" => format!(
            "Remote Control connects a terminal session to claude.ai, and this session is already running as a cloud session: {CLAUDE_AI}/code/{id}."
        ),
        "permissions" => {
            let settings = settings();
            if !cloud_container(get) || !settings.project {
                return None;
            }
            if settings.managed_rules_only {
                "Your organization manages the permission rules for this session, so permission rules in your own settings files don't apply. To change a rule, contact your admin.".to_string()
            } else {
                "This cloud session has no permissions panel. Its rules come from its settings files: in a session with one repository, ask Claude to edit .claude/settings.json, and commit it to the repository to keep it for later sessions. Auto mode rules can't be set that way: a cloud session doesn't read them from that file or from ~/.claude/settings.json on your machine. For what each session reads, see https://code.claude.com/docs/en/settings#settings-in-cloud-sessions".to_string()
            }
        }
        _ => return None,
    })
}

fn slash_notice_in(typed: &str, get: Getter<'_>, chat: bool, settings: impl FnOnce() -> Settings) -> Option<String> {
    let id = session_id(get)?;
    let row = crate::commands::registry_row(crate::commands::canonical(typed))?;
    let name = row.name.trim_start_matches('/');
    if !matches!(name, "teleport" | "session" | "remote-control" | "permissions") {
        return None;
    }
    if chat {
        return Some(IN_CHAT.to_string());
    }
    notice(name, &id, get, settings)
}

pub(crate) fn slash_notice(typed: &str) -> Option<String> {
    slash_notice_in(typed, &crate::env_registry::process_env, crate::chrome::cowork_chat(), || Settings {
        project: crate::config::setting_source_enabled("projectSettings"),
        managed_rules_only: crate::config::settings_sources()
            .iter()
            .any(|(name, source)| name == "policySettings" && source.get("allowManagedPermissionRulesOnly") == Some(&serde_json::Value::Bool(true))),
    })
}

fn plan_usage_elsewhere_in(get: Getter<'_>) -> Option<String> {
    session_id(get).map(|_| format!("Plan usage isn't shown in this chat. To see it, open Settings \u{2192} Usage on claude.ai: {CLAUDE_AI}/settings/usage"))
}

pub(crate) fn plan_usage_elsewhere() -> Option<String> {
    plan_usage_elsewhere_in(&crate::env_registry::process_env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn runner_env(id: &str) -> HashMap<&'static str, String> {
        HashMap::from([
            ("CLAUDE_CODE_REMOTE", "true".to_string()),
            ("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE", "self_hosted".to_string()),
            ("CLAUDE_CODE_REMOTE_SESSION_ID", id.to_string()),
        ])
    }

    fn settings(project: bool, managed_rules_only: bool) -> impl FnOnce() -> Settings {
        move || Settings { project, managed_rules_only }
    }

    #[test]
    fn a_session_the_runner_started_answers_local_only_commands_with_where_to_go() {
        let env = runner_env("cse_01AbC");
        let get = |name: &str| env.get(name).cloned();
        let notice = |typed: &str| slash_notice_in(typed, &get, false, settings(true, false));
        assert_eq!(
            notice("tp").as_deref(),
            Some("/teleport pulls a cloud session into a terminal on your own machine, so it can't run from inside this session. To continue this session locally, run claude --teleport session_01AbC from a checkout of this repository. On claude.ai you can also choose Open in \u{2192} Terminal from the session menu, which copies that command.")
        );
        assert_eq!(
            notice("session").as_deref(),
            Some("This session is already running as a cloud session: https://claude.ai/code/session_01AbC. To continue it in your terminal, run claude --teleport session_01AbC from a checkout of this repository.")
        );
        assert_eq!(
            notice("rc").as_deref(),
            Some("Remote Control connects a terminal session to claude.ai, and this session is already running as a cloud session: https://claude.ai/code/session_01AbC.")
        );
        assert!(notice("permissions").is_some_and(|text| text.starts_with("This cloud session has no permissions panel.")));
        assert!(slash_notice_in("permissions", &get, false, settings(true, true)).is_some_and(|text| text.starts_with("Your organization manages the permission rules")));
        assert_eq!(slash_notice_in("permissions", &get, false, settings(false, false)), None, "project settings are not read");
        for typed in ["usage", "model", "mcp", "help", "no-such-command"] {
            assert_eq!(notice(typed), None, "{typed}");
        }
        assert_eq!(slash_notice_in("teleport", &get, true, settings(true, false)).as_deref(), Some(IN_CHAT));
        assert_eq!(
            plan_usage_elsewhere_in(&get).as_deref(),
            Some("Plan usage isn't shown in this chat. To see it, open Settings \u{2192} Usage on claude.ai: https://claude.ai/settings/usage")
        );

        for id in ["", "cse_bad id", "session_x/../y"] {
            let env = runner_env(id);
            let get = |name: &str| env.get(name).cloned();
            assert_eq!(slash_notice_in("teleport", &get, false, settings(true, false)), None, "{id:?}");
            assert_eq!(plan_usage_elsewhere_in(&get), None, "{id:?}");
        }
    }
}
