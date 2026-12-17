#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Category {
    Interface,
    Commands,
    ModelInput,
    SkillsAndAgents,
    Notices,
    Background,
    Security,
    Other,
}

impl Category {
    pub(crate) const ALL: [Category; 8] = [
        Category::Interface,
        Category::Commands,
        Category::ModelInput,
        Category::SkillsAndAgents,
        Category::Notices,
        Category::Background,
        Category::Security,
        Category::Other,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Category::Interface => "Interface",
            Category::Commands => "Commands",
            Category::ModelInput => "What Claude sees",
            Category::SkillsAndAgents => "Skills and agents",
            Category::Notices => "Notices",
            Category::Background => "Background",
            Category::Security => "Security",
            Category::Other => "Other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    Interactive,
    InteractiveMac,
    Verbs,
    YouShouldKnow,
    Diff,
    AgentsMd,
    Mods,
    Telemetry,
    Privacy,
    Seated,
}

#[derive(Debug)]
pub(crate) struct BuiltIn {
    pub(crate) name: &'static str,
    pub(crate) display_name: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) category: Category,
    pub(crate) description: &'static str,
    pub(crate) default_enabled: bool,
    pub(crate) policy_only: bool,
    gate: Gate,
}

impl BuiltIn {
    pub(crate) fn id(&self) -> String {
        format!("{}@builtin", self.name)
    }

    pub(crate) fn is_available(&self, interactive: bool) -> bool {
        // Serve children can list plugin authoring but cannot run it.
        (self.gate != Gate::Mods || crate::runtime_env::var_os("CLAUDE_CODE_MCP_SERVE_CHILD").is_none())
            && self.listed(interactive)
    }

    pub(crate) fn listed(&self, interactive: bool) -> bool {
        let remote = crate::env_registry::js_truthy("CLAUDE_CODE_REMOTE");
        let serve_child = crate::runtime_env::var_os("CLAUDE_CODE_MCP_SERVE_CHILD").is_some();
        let dm = interactive && !remote && !serve_child && crate::flags::on("tengu_dreamy_sunbeam");
        let pinned_on = |key: &str| !matches!(crate::config::growthbook_pinned(key), Some(serde_json::Value::Bool(false)));
        match self.gate {
            Gate::Interactive => dm,
            Gate::InteractiveMac => dm && cfg!(target_os = "macos"),
            Gate::Verbs => {
                dm || (!interactive
                    && !serve_child
                    && crate::runtime_env::var_os("CLAUDE_JOB_DIR").is_none()
                    && !crate::env_registry::js_truthy("CLAUDE_CODE_EVAL_CONFINED")
                    && !remote)
            }
            Gate::YouShouldKnow => {
                !serve_child
                    && crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref() != Ok("local-agent")
                    && crate::config::growthbook_feature("tengu_jolly_dewdrop") == Some(serde_json::Value::Bool(true))
                    && crate::policy_limits::observer_allowed()
            }
            Gate::Diff => interactive && pinned_on("tengu_quiet_dolphin"),
            Gate::AgentsMd => pinned_on("tengu_agents_md_mod"),
            Gate::Mods => crate::config::growthbook_feature("tengu_plugin_hooks_modules") != Some(serde_json::Value::Bool(false)),
            Gate::Telemetry => !crate::config::analytics_disabled(),
            Gate::Privacy => pinned_on("tengu_wise_newt"),
            Gate::Seated => crate::config::sec_default_seated(),
        }
    }
}

pub(crate) static CATALOG: [BuiltIn; 14] = [
    BuiltIn {
        name: "cc-plugin-diff",
        display_name: "Diff",
        summary: "/diff, changed files and hunks",
        category: Category::Commands,
        description: "The diff panel as a plugin pane: /diff, the changed files and their hunks beside the transcript, refreshed as Claude edits",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Diff,
    },
    BuiltIn {
        name: "cc-plugin-promos",
        display_name: "Extras",
        summary: "/stickers and other extras",
        category: Category::Commands,
        description: "Commands that point to Anthropic extras",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Interactive,
    },
    BuiltIn {
        name: "cc-plugin-title-mark",
        display_name: "Tab title mark",
        summary: "The busy mark in the tab title",
        category: Category::Interface,
        description: "The mark before the terminal tab's title: turning while Claude works, still while it rests or waits on you",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Interactive,
    },
    BuiltIn {
        name: "cc-plugin-terminal-progress",
        display_name: "Terminal progress",
        summary: "The busy bar while Claude works",
        category: Category::Interface,
        description: "The terminal's progress bar, busy while Claude works",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Interactive,
    },
    BuiltIn {
        name: "cc-plugin-keep-awake",
        display_name: "Keep awake",
        summary: "No sleep while Claude works",
        category: Category::Background,
        description: "Keeps this computer from going to sleep while Claude works",
        default_enabled: true,
        policy_only: false,
        gate: Gate::InteractiveMac,
    },
    BuiltIn {
        name: "cc-plugin-example-prompts",
        display_name: "Example prompts",
        summary: "The example in an empty prompt",
        category: Category::Interface,
        description: "The dim Try \"\u{2026}\" example in a new session's empty prompt box",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Interactive,
    },
    BuiltIn {
        name: "cc-plugin-verbs",
        display_name: "Spinner verbs",
        summary: "The words beside the spinner",
        category: Category::Interface,
        description: "The playful words: the spinner's while Claude works, and the one that closes a turn. Turned off, they read Working and Worked.",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Verbs,
    },
    BuiltIn {
        name: "cc-plugin-you-should-know",
        display_name: "You should know",
        summary: "Notes on what you might miss",
        category: Category::Notices,
        description: "You should know: a side agent watches your back while Claude works on longer tasks. It looks for things worth knowing that you might miss, and surfaces them above the prompt.",
        default_enabled: false,
        policy_only: false,
        gate: Gate::YouShouldKnow,
    },
    BuiltIn {
        name: "cc-plugin-plugin-authoring",
        display_name: "Plugin authoring",
        summary: "How to write and debug plugins",
        category: Category::SkillsAndAgents,
        description: "Plugin authoring: Claude knows how a plugin of function hooks is written, typed and debugged against this build",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Mods,
    },
    BuiltIn {
        name: "cc-plugin-tips",
        display_name: "Spinner tips",
        summary: "The tip line under the spinner",
        category: Category::Interface,
        description: "Spinner tips: the tip line under the spinner while Claude works. Off, only tips from spinnerTipsOverride or another plugin show",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Interactive,
    },
    BuiltIn {
        name: "cc-plugin-sec-default",
        display_name: "Security default",
        summary: "Guards your organization's policy",
        category: Category::Security,
        description: "Security default: seated outermost on a machine with managed settings, for Team and Enterprise organizations and wherever the HIPAA mod is on unless managed prependPlugins is set, in which case the organization lists cc-plugin-sec-default@builtin there or not; keeps the organization's classic hooks, prompt content, settings and tool policy out of reach of the plugins a person installs, and keeps those plugins from running the model's call before it is allowed",
        default_enabled: true,
        policy_only: true,
        gate: Gate::Seated,
    },
    BuiltIn {
        name: "cc-plugin-agents-md",
        display_name: "AGENTS.md",
        summary: "AGENTS.md as project instructions",
        category: Category::ModelInput,
        description: "AGENTS.md as project instructions: by default loaded where the project has no CLAUDE.md; by its instructionFiles option, loaded beside CLAUDE.md, left out, or with the project instructions dropped",
        default_enabled: true,
        policy_only: false,
        gate: Gate::AgentsMd,
    },
    BuiltIn {
        name: "cc-plugin-telemetry",
        display_name: "Plugin telemetry",
        summary: "Lets plugins log analytics events",
        category: Category::Background,
        description: "Telemetry: a plugin logs an analytics event through $.telemetry.log or marks a feature's use through $.telemetry.mark, sent as first-party rows in batches",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Telemetry,
    },
    BuiltIn {
        name: "cc-plugin-privacy",
        display_name: "Privacy",
        summary: "Blocks your email as a client ID",
        category: Category::Security,
        description: "Privacy: refuses a call that sends the signed-in account's or git's email address as a client's identity, and a user-tier plugin's own read of the session's identity",
        default_enabled: true,
        policy_only: false,
        gate: Gate::Privacy,
    },
];

pub(crate) fn available(interactive: bool) -> Vec<&'static BuiltIn> {
    CATALOG.iter().filter(|built| built.is_available(interactive)).collect()
}

pub(crate) fn find(name: &str) -> Option<&'static BuiltIn> {
    let name = name.strip_suffix("@builtin").unwrap_or(name);
    CATALOG.iter().find(|built| built.name == name)
}

const COMMANDS: [(&str, &str); 2] = [("stickers", "cc-plugin-promos"), ("radio", "cc-plugin-promos")];

pub(crate) fn off_command_reason(name: &str) -> Option<String> {
    let plugin = COMMANDS.iter().find(|(command, _)| *command == name).map(|(_, plugin)| *plugin)?;
    let built = find(plugin)?;
    if !built.is_available(true) || crate::commands::builtin_running(plugin) {
        return None;
    }
    let locked = crate::config::setting_by_source("enabledPlugins")
        .iter()
        .any(|(source, table)| source == "policySettings" && table.get(built.id()).and_then(serde_json::Value::as_bool) == Some(false));
    let which = if locked { "your organization turned off." } else { "is turned off. Turn it on in /plugin." };
    Some(format!("/{name} comes from {}, which {which}", built.display_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_built_in_groups_under_a_heading_the_panel_names() {
        let labels: Vec<&str> = Category::ALL.iter().map(|category| category.label()).collect();
        assert_eq!(
            labels,
            ["Interface", "Commands", "What Claude sees", "Skills and agents", "Notices", "Background", "Security", "Other"]
        );
        assert_eq!(find("cc-plugin-verbs@builtin").map(|built| built.display_name), Some("Spinner verbs"));
        assert!(find("cc-plugin-easel").is_none());
    }

    #[test]
    fn only_a_built_in_plugins_own_commands_say_which_plugin_they_come_from() {
        assert_eq!(off_command_reason("help"), None);
        let promos = find("cc-plugin-promos").expect("catalogued");
        let reason = off_command_reason("stickers");
        if promos.is_available(true) && !crate::commands::builtin_running("cc-plugin-promos") {
            assert_eq!(reason.as_deref(), Some("/stickers comes from Extras, which is turned off. Turn it on in /plugin."));
        } else {
            assert_eq!(reason, None);
        }
    }
}
