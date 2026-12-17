use std::path::{Path, PathBuf};

use crate::config;

#[derive(Debug, Clone)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub prompt: String,
    pub allowed_tools: Option<String>,
    pub disallowed_tools: Option<String>,
    pub model: Option<String>,
    pub source: PathBuf,
    pub plugin_repository: Option<String>,
    pub scope: CommandScope,
    pub disable_model_invocation: bool,
    pub(crate) workflow: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandScope {
    User,
    Project,
    Plugin,
}

pub fn command_source(scope: CommandScope) -> &'static str {
    match scope {
        CommandScope::User => "userSettings",
        CommandScope::Project => "projectSettings",
        CommandScope::Plugin => "plugin",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandGroup {
    Builtin,
    Skill,
}

#[derive(Debug, Clone, Copy)]
pub struct SlashCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub search: Option<&'static str>,
    pub aliases: &'static [&'static str],
    pub group: CommandGroup,
    pub tag: Option<&'static str>,
    pub headless: bool,
    pub in_table: bool,
}

impl SlashCommand {
    pub fn search_text(&self) -> &'static str {
        self.search.unwrap_or(self.description)
    }

    pub fn argument_hint(&self) -> Option<&'static str> {
        match self.name {
            "/add-dir" | "/cd" => Some("<path>"),
            "/autocompact" => Some("[auto|<tokens>]"),
            "/branch" | "/clear" => Some("[name]"),
            "/btw" => Some("[question]"),
            "/compact" => Some("<optional custom summarization instructions>"),
            "/config" => Some("[key=value]"),
            "/export" => Some("[filename]"),
            "/fast" | "/focus" => Some("[on|off]"),
            "/feedback" | "/bug" => Some("[report]"),
            "/fork" => Some("[prompt]"),
            "/help" => Some("[command]"),
            "/ide" => Some("[open]"),
            "/import" => Some("[codex|gemini|cursor] [--dry-run]"),
            "/mcp" => Some("[reconnect|enable|disable [<server>|all]]"),
            "/model" => Some("[model]"),
            "/output-style" => Some("[style]"),
            "/plan" => Some("[open|<description>]"),
            "/reload-plugins" => Some("[--force]"),
            "/subtask" => Some("<task>"),
            "/tui" => Some("[classic|fullscreen]"),
            "/ultraplan" => Some("<prompt>"),
            "/voice" => Some("[hold|tap|off]"),
            "/claude-approvals" => Some("[what to change or explain]"),
            "/eval-builder" => Some("[question about the eval]"),
            "/claude-code-docs" => Some("[question]"),
            "/design-sync" => Some("[<project hint, e.g. \"Acme DS\">]"),
            "/debug" => Some("[issue description]"),
            "/batch" => Some("<instruction>"),
            "/loop" => Some("[interval] [prompt]"),
            "/doctor" => Some("[prompt-audit [<path>]]"),
            "/code-review" if crate::ultrareview::rolled_out() => Some("[low|medium|high|xhigh|max|ultra] [--fix] [--comment] [<pr#>|<branch>|<path>] [--max-findings <n>|all]"),
            "/code-review" => Some("[low|medium|high|xhigh|max] [--fix] [--comment] [<pr#>|<branch>|<path>] [--max-findings <n>|all]"),
            "/simplify" => Some("[<target>]"),
            _ => None,
        }
    }
}

const fn builtin(
    name: &'static str,
    description: &'static str,
    aliases: &'static [&'static str],
) -> SlashCommand {
    SlashCommand {
        name,
        description,
        search: None,
        aliases,
        group: CommandGroup::Builtin,
        tag: None,
        headless: false,
        in_table: true,
    }
}

impl SlashCommand {
    const fn headless(self) -> SlashCommand {
        SlashCommand { headless: true, ..self }
    }

    const fn terminal_only(self) -> SlashCommand {
        SlashCommand { headless: false, ..self }
    }

    const fn in_table(self) -> SlashCommand {
        SlashCommand { in_table: true, ..self }
    }

    const fn unregistered(self) -> SlashCommand {
        SlashCommand { in_table: false, ..self }
    }
}

const fn skill(
    name: &'static str,
    description: &'static str,
    aliases: &'static [&'static str],
) -> SlashCommand {
    SlashCommand {
        name,
        description,
        search: None,
        aliases,
        group: CommandGroup::Skill,
        tag: None,
        headless: true,
        in_table: false,
    }
}

const fn skill_with_search(
    name: &'static str,
    description: &'static str,
    search: &'static str,
    aliases: &'static [&'static str],
) -> SlashCommand {
    SlashCommand {
        name,
        description,
        search: Some(search),
        aliases,
        group: CommandGroup::Skill,
        tag: None,
        headless: true,
        in_table: false,
    }
}

pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/deep-research",
        description: "Deep research harness — fan-out web searches, fetch sources, adversarially verify claims, synthesize a cited report.",
        search: None,
        aliases: &[],
        group: CommandGroup::Skill,
        tag: Some("[dynamic workflow]"),
        headless: true,
        in_table: false,
    },
    skill("/design", "Grant or revoke Claude agent access to your Design projects", &[]),
    skill_with_search(
        "/design-sync",
        "Sync your design system to Claude Design",
        "Sync a React design system to Claude Design. Bundles the real component code (from Storybook or a bare package) and uploads it. Use when the user runs /design-sync or says \"sync my design system to Claude Design.\"",
        &[],
    ),
    skill_with_search(
        "/artifact-diagramming",
        "Diagramming guidance for Artifacts",
        "Diagramming know-how for Artifacts - when a picture earns its place, how to draw one that shows the real mechanism, and the inline-SVG mechanics that keep it legible in both themes.",
        &[],
    ),
    skill_with_search(
        "/dataviz",
        "Chart and dashboard design guidance",
        "Use this skill whenever you are about to create ANY chart, graph, plot, dashboard, or data visualization, in ANY output medium — an HTML or React artifact, inline SVG, plotting code in any library (matplotlib, plotly, d3, Recharts, …), an image/PNG you will render and upload, or a chart shared into Slack. Read it BEFORE writing the first line of chart code, choosing chart colors, building a stat tile / meter / KPI row, or laying out a dashboard. When the destination is a first-party document connector (host-designated, never self-described) that renders live charts, hand it the rows (inline, or as an uploaded data file the chart cites) rather than a rendered PNG/SVG — a picture of a chart loses hover, data inspection and per-value comments. Produces visualizations that read as one system — elegant, accessible, consistent in light and dark — using a brand-neutral placeholder palette you swap for your own. Teaches a design-system-agnostic method: a form heuristic, a color formula with a runnable validator, mark specs, and interaction rules. A validated default palette is documented in `references/palette.md` — swap that file's values for your brand's. Triggers on: \"chart\", \"graph\", \"plot\", \"data viz\", \"visualization\", \"dashboard\", \"analytics\", \"visualize data\", \"categorical colors\", \"sequential / diverging palette\", \"stat tile\", \"sparkline\", \"heatmap\", \"legend\", \"axis\", \"tooltip\", \"chart colors\", \"color by series\".",
        &[],
    ),
    skill_with_search(
        "/update-config",
        "Change settings: hooks, permissions, environment variables",
        "Use this skill to configure the Claude Code harness via settings.json. Automated behaviors (\"from now on when X\", \"each time X\", \"whenever X\", \"before/after X\") require hooks configured in settings.json - the harness executes these, not Claude, so memory/preferences cannot fulfill them. Also use for: permissions (\"allow X\", \"add permission\", \"move permission to\"), env vars (\"set X=Y\"), hook troubleshooting, or any changes to settings.json/settings.local.json files. Examples: \"allow npm commands\", \"add bq permission to global settings\", \"move permission to user settings\", \"set DEBUG=true\", \"when claude stops show X\". For simple settings like theme/model, suggest the /config command.",
        &[],
    ),
    skill_with_search(
        "/verify",
        "Try your change and report if it works",
        "Verify that a code change actually does what it's supposed to by exercising it end-to-end and observing behavior — drive the affected flow, not just tests or typecheck. Run before committing nontrivial changes; bootstraps this repo's project verify skill if none exists yet. Don't invoke it on a diff that only touches tests, docs, or other code with no runtime surface to drive (a change to product source always has one) — there's nothing to observe.",
        &[],
    ),
    skill_with_search(
        "/debug",
        "Turn on debug logging and investigate problems",
        "Enable debug logging for this session and help diagnose issues",
        &[],
    ),
    skill_with_search(
        "/code-review",
        "Review the current diff or a PR for bugs",
        "Review the current diff, or a PR number/branch/path target, for correctness bugs (plus, from medium up on most models, broken CLAUDE.md rules; for cleanups, see /simplify) at the effort level given first, before any target (low|medium|high|xhigh|max: from few high-confidence findings to many, some uncertain); with no level given, it reuses the level you typed last. Pass --comment to post findings as inline PR comments, or --fix to apply them to the working tree after the review. Pass --max-findings <n> to report up to n findings, or --max-findings all for every finding. The choice stays until you pass --max-findings default.",
        &["review"],
    ),
    skill_with_search(
        "/simplify",
        "Clean up the changed code without changing behavior",
        "Review the changed code for reuse, simplification, efficiency, and altitude cleanups, then apply the fixes. Quality only — it does not hunt for bugs; use /code-review for that.",
        &[],
    ),
    skill_with_search(
        "/batch",
        "Plan a large change; background agents each open a PR",
        "Research and plan a large-scale change, then execute it in parallel across 5–30 isolated worktree agents that each open a PR.",
        &[],
    ),
    skill_with_search(
        "/fewer-permission-prompts",
        "Pre-approve safe read-only commands based on your usage",
        "Scan your transcripts for common read-only Bash and MCP tool calls, then add a prioritized allowlist to project .claude/settings.json to reduce permission prompts.",
        &[],
    ),
    skill_with_search(
        "/doctor",
        "Health-check your setup and fix issues: installation, unused extensions, duplicated or bloated memory files, slow hooks, updates, permissions",
        "Health-check the user's Claude Code setup and fix issues: diagnose installation health — what the `claude doctor` terminal diagnostics cover — from local data (duplicate or leftover installs, PATH, unparseable settings files, broken or colliding agent definitions, skills whose frontmatter fails to parse); find unused skills, MCP servers, and plugins versus their context cost and disable dead weight; deduplicate local CLAUDE.md files against checked-in ones; trim checked-in CLAUDE.md files by cutting content a session could derive from the codebase (directory layouts, tech-stack lists, architecture overviews) while keeping gotchas, rationale, and non-standard conventions; migrate always-loaded CLAUDE.md guidance into lazy skills and nested CLAUDE.md files; flag slow hooks and context-heavy extensions; check the installed version is current; make auto mode the default permission mode; and pre-approve frequently denied read-only commands. Use when the user asks for a doctor run, checkup, audit, tune-up, or cleanup of their Claude Code setup or configuration.",
        &["checkup"],
    ),
    skill_with_search(
        "/loop",
        "Repeat a prompt or command on an interval (e.g. /loop 5m /foo)",
        "Run a prompt or slash command on a recurring interval (e.g. /loop 5m /foo). Omit the interval to let the model self-pace.",
        &["proactive"],
    ),
    skill_with_search(
        "/claude-api",
        "Build and debug apps that use the Claude API",
        "Reference for the Claude API / Anthropic SDK — model ids, pricing, params, streaming, tool use, MCP, agents, caching, token counting, model migration.
TRIGGER — read BEFORE opening the target file; don't skip because it \"looks like a one-liner\" — whenever: the prompt names Claude/Anthropic in any form (Claude, Anthropic, Fable, Opus, Sonnet, Haiku, `anthropic`, `@anthropic-ai`, `claude-*`, `us.anthropic.*`, `[1m]`); the user asks about an LLM (pricing/model choice/limits/caching) — never answer from memory; OR the task is LLM-shaped with provider unstated (agent/MCP/tool-definition/multi-agent/RAG/LLM-judge/computer-use; generate/summarize/extract/classify/rewrite/converse over NL; debugging refusals/cutoffs/streaming/tool-calls/tokens).
SKIP only when another provider is being worked on (overrides all triggers): OpenAI/GPT/Gemini/Llama/Mistral/Cohere/Ollama named in the query; OR `grep -rE 'openai|langchain_openai|google.generativeai|genai|mistralai|cohere|ollama'` over the project hits (run this grep FIRST if no provider named — don't Read the file).",
        &[],
    ),
    skill_with_search(
        "/workflow-authoring",
        "Load the reference for writing Workflow tool scripts",
        "Reference for writing a Workflow tool script (script API and gotchas, resume, quality patterns, worked examples). Load before authoring a script for a workflow the user already opted into; it does not itself authorize running one.",
        &[],
    ),
    skill_with_search(
        "/run",
        "Launch this project’s app to see your change working",
        "Launch and drive this project's app to see a change working. Use when asked to run, start, or screenshot the app, or to confirm a change works in the real app (not just tests). First looks for a project skill that already covers launching the app; otherwise falls back to built-in patterns per project type (CLI, server, TUI, Electron, browser-driven, library).",
        &[],
    ),
    skill_with_search(
        "/run-skill-generator",
        "Create a skill that knows how to run this project’s app",
        "Author or improve the run-<unit> skill - a per-project skill that tells agents how to build, launch, and drive this project's app. Use when the user asks to set up the project, get it running, write run instructions, or verify build/run steps work from a clean environment.",
        &[],
    ),
    skill_with_search(
        "/plugin-authoring",
        "Write a mod: a live pane, view or behaviour change in Claude Code",
        "Make a mod: a change to Claude's own interface or behaviour, such as a theme, a panel or pane that stays beside the chat and updates, a band, status line, toast, slash command, or hook on tool calls. Use to make, change or debug a mod or its hooks module.",
        &[],
    ),
    builtin("/add-dir", "Add a working directory", &[]),
    builtin("/autocompact", "Set how full the context gets before auto-summarizing", &[]).headless(),
    builtin("/fork", "Copy this conversation into a new background session and keep working here", &[]),
    builtin("/subtask", "Send a subagent off with your full context; its result comes back here", &[]),
    builtin("/branch", "Create a branch of the current conversation at this point", &[]),
    builtin("/btw", "Ask a side question without interrupting Claude", &[]),
    builtin("/cd", "Move this session to a new working directory", &[]),
    builtin("/clear", "Start a new session with empty context; loops carry over, and the old one stays in /resume", &["reset", "new"]).headless(),
    builtin("/color", "Set the prompt bar color for this session", &[]).headless(),
    builtin("/compact", "Free up context by summarizing the conversation so far", &[]).headless(),
    builtin("/config", "Open settings", &["settings"]).headless(),
    builtin("/output-style", "List output styles or switch to one", &[]).headless(),
    builtin("/copy", "Copy the last response to clipboard (/copy 2 for the one before)", &[]),
    builtin("/context", "Show what fills the context", &[]).headless(),
    builtin("/diff", "Toggle the diff panel showing uncommitted changes", &[]),
    builtin("/background", "Send this session to the background and free the terminal", &["bg"]),
    builtin("/effort", "Set the model's effort level", &[]).headless(),
    builtin("/exit", "Exit the CLI", &["quit"]),
    builtin("/fast", "Toggle fast mode", &[]).headless(),
    builtin("/focus", "Toggle focus view: just your prompt, summary, and response", &[]).headless(),
    builtin("/help", "Show help and available commands", &[]),
    builtin("/ide", "Manage IDE integrations and show status", &[]),
    skill("/init", "Initialize a new CLAUDE.md file with codebase documentation", &[]).in_table(),
    builtin("/keybindings", "Open your keyboard shortcuts file", &[]),
    builtin("/mcp", "Manage MCP servers", &[]).headless(),
    builtin("/memory", "Edit CLAUDE.md files and memory settings", &[]),
    builtin("/mobile", "Show QR code to download the Claude mobile app", &["ios", "android"]),
    builtin("/model", "Switch model", &[]).headless(),
    builtin("/plugin", "Manage Claude Code plugins", &["plugins", "marketplace"]),
    builtin("/changelog", "View release notes", &["release-notes"]),
    builtin("/reload-plugins", "Activate pending plugin changes in the current session", &[]).headless(),
    builtin("/reload-skills", "Pick up skills added or changed on disk during this session", &[]).headless(),
    builtin("/rename", "Rename the current conversation", &["name"]).headless(),
    builtin("/resume", "Resume a previous session", &["continue"]),
    builtin("/skills", "List available skills", &[]),
    builtin("/status", "Show version, account, model, MCP servers, and setup warnings", &[]),
    skill("/statusline", "Set up the status line", &[]).terminal_only().in_table(),
    builtin("/theme", "Change the theme", &[]),
    builtin("/tui", "Set the terminal UI renderer (classic | fullscreen)", &[]),
    builtin("/bug", "Report a bug or share your session", &["share"]),
    builtin("/feedback", "Send feedback to Anthropic or report a bug", &[]),
    builtin("/rewind", "Restore earlier code, conversation, or both", &["checkpoint", "undo"]),
    skill("/security-review", "Complete a security review of the pending changes on the current branch", &[]).in_table(),
    builtin("/terminal-setup", "Set up Shift+Enter for newlines", &[]),
    builtin("/usage", "Show session cost, plan usage, and activity stats", &["cost", "stats"]).headless(),
    skill("/insights", "Generate a report analyzing your Claude Code sessions", &[]).in_table(),
    builtin("/recap", "Generate a one-line session recap now", &[]).headless(),
    builtin("/permissions", "Manage allow and deny tool permission rules", &["allowed-tools"]),
    builtin("/plan", "Turn on plan mode or view the plan", &[]),
    builtin("/powerup", "Learn Claude Code features in short lessons", &[]),
    builtin("/goal", "Set a goal Claude checks before stopping", &[]).headless(),
    builtin("/hooks", "View hook configurations for tool events", &[]),
    builtin("/export", "Export this session to a file or clipboard", &[]),
    builtin("/sandbox", "◯ sandbox disabled (⏎ to configure)", &[]),
    builtin("/workflows", "Browse running and completed workflows", &[]),
    builtin("/login", "Sign in with your Anthropic account", &[]),
    builtin("/logout", "Sign out from your Anthropic account", &[]),
    builtin("/tasks", "View and manage this session's background work", &["bashes"]),
    builtin("/list-agents", "List subagents, teammates, and other Claude sessions you can message", &["peers"]).headless(),
    skill("/team-onboarding", "Help teammates ramp on Claude Code with a guide from your usage", &[]).in_table(),
];

pub(crate) const HIDDEN_COMMANDS: &[SlashCommand] = &[builtin(
    "/agents",
    "(removed) Ask Claude to create/manage subagents, or edit .claude/agents/",
    &[],
).headless()];

pub const HEAPDUMP: SlashCommand = builtin(
    "/heapdump",
    "Dump the JS heap to the Desktop; on Linux with no Desktop folder, the home directory",
    &[],
)
.headless();

const EXTRA_USAGE: SlashCommand = builtin("/extra-usage", "Renamed to /usage-credits", &[]);

const PASSES: SlashCommand = builtin("/passes", "Share a free week of Claude Code with friends", &[]);

pub fn hidden_commands() -> Vec<&'static SlashCommand> {
    let mut hidden: Vec<&'static SlashCommand> = HIDDEN_COMMANDS.iter().collect();
    if crate::usage_credits::enabled() {
        hidden.push(&EXTRA_USAGE);
    }
    if !crate::account_commands::passes_listed() {
        hidden.push(&PASSES);
    }
    if crate::tui::heapdump_enabled() {
        hidden.push(&HEAPDUMP);
    }
    hidden
}

pub const SESSION_COMMAND: SlashCommand =
    builtin("/session", "Show cloud session URL and QR code", &["remote"]);

const GATED_COMMANDS: &[SlashCommand] = &[
    skill_with_search(
        "/claude-approvals",
        "Edit, explain, or tune a Claude Approvals policy file or classifier",
        "Use BEFORE creating, changing, cleaning up or explaining a Claude Approvals policy file (.claude/approvals.yml) or custom classifier (.claude/classifiers/), or answering a question about its check, cost or speed. Edits that look harmless can let changes merge unreviewed. Also before or after anybody uninstalls or suspends the Claude GitHub App. Not for CODEOWNERS, branch protection, GitHub Actions or Claude Code's own permission settings.",
        &[],
    ),
    skill_with_search(
        "/setup-claude",
        "Guided setup \u{2014} pick a role, install a plugin, try a skill, connect tools",
        "Guided setup \u{2014} pick a role, install a matching plugin, try a skill, connect tools. Use when: set up claude, setup claude, set up cowork, setup cowork, get started with claude, claude onboarding.",
        &["setup-cowork"],
    ),
    skill_with_search(
        "/explain-usage",
        "See where this session\u{2019}s tokens went, in plain words",
        include_str!("../assets/bundled-skills/explain-usage/description.txt"),
        &[],
    ),
    skill_with_search(
        "/eval-builder",
        "Measure how well /code-review and Approvals classifiers work on this repo",
        crate::skills::EVAL_BUILDER_DESCRIPTION,
        &[],
    ),
    skill_with_search(
        "/claude-code-docs",
        "Answer questions about Claude Code features and settings",
        include_str!("../assets/bundled-skills/claude-code-docs/description.txt"),
        &[],
    ),
    skill_with_search(
        "/claude-in-chrome",
        "Let Claude browse and interact with pages in your Chrome",
        "Automates your Chrome browser to interact with web pages - clicking elements, filling forms, capturing screenshots, reading console logs, and navigating sites. Opens pages in new tabs within your existing Chrome session. Requires site-level permissions before executing (configured in the extension).",
        &[],
    ),
    builtin(
        "/advisor",
        "Let Claude consult a stronger model at key moments",
        &[],
    ),
    builtin(
        "/auto-mode-setup",
        "Teach auto mode about your environment",
        &[],
    ).headless(),
    builtin("/chrome", "Open Claude in Chrome settings", &[]),
    builtin("/desktop", "Continue the current session in Claude Desktop", &["app"]),
    builtin(
        "/import",
        "Import config from another AI coding agent",
        &[],
    ),
    builtin(
        "/remote-control",
        "Control this session from your phone or claude.ai/code",
        &["rc"],
    ),
    builtin(
        "/remote-env",
        "Choose the default environment for cloud agents",
        &[],
    ),
    builtin(
        "/skill-doctor",
        "Show which loaded skills are unused and costing context",
        &[],
    ).headless().unregistered(),
    builtin(
        "/teleport",
        "Resume a cloud session here",
        &["tp"],
    ),
    builtin(
        "/ultrareview",
        "Start a cloud agent that finds and verifies bugs in your branch",
        &[],
    ),
    builtin("/upgrade", "Upgrade your plan for higher rate limits and more Opus", &[]),
    builtin(
        "/usage-credits",
        "Configure usage credits or request them from your admin when you hit a limit",
        &[],
    ),
    builtin("/stop", "Stop this background session; transcript and worktree are kept", &[]),
    builtin("/privacy-settings", "View and update your privacy settings", &[]),
    builtin("/rate-limit-options", "Manage usage limits and upgrade options", &[]),
    PASSES,
    builtin("/web-setup", "Set up cloud sessions with your GitHub account", &[]),
    builtin(
        "/install-github-app",
        "Set up Claude GitHub Actions for a repository",
        &[],
    ),
    builtin("/install-slack-app", "Install the Claude Slack app", &[]),
    builtin(
        "/ultraplan",
        "Draft an editable plan in a cloud session (a few minutes) \u{b7} See https://code.claude.com/docs/en/claude-code-on-the-web",
        &[],
    ),
    builtin(
        "/autofix-pr",
        "Monitor and autofix any issues with the current PR",
        &[],
    ),
    // The schedule skill's typed command row; `/routines` is its alias.
    builtin(
        "/schedule",
        "Create and manage scheduled tasks that run in the cloud",
        &["routines"],
    ),
    builtin(
        "/cloud-plugins",
        "Choose whether cloud sessions use the plugins enabled on this machine",
        &[],
    ),
    builtin(
        "/setup-bedrock",
        "Change Amazon Bedrock authentication, region, or pinned models",
        &[],
    ),
    builtin(
        "/setup-vertex",
        "Change Google Vertex AI authentication, project, region, or pinned models",
        &[],
    ),
    builtin(
        "/artifacts",
        "Browse your published and shared artifacts",
        &[],
    ),
    builtin("/brief", "Toggle brief-only mode", &[]),
    builtin(
        "/design-login",
        "Authorize design-system access for /design-sync with your claude.ai account",
        &[],
    ),
    builtin("/daemon", "Manage background services and routines", &[]).headless().unregistered(),
    builtin("/voice", "Toggle voice mode", &[]),
    builtin("/scroll-speed", "Adjust mouse wheel scroll speed", &[]),
    builtin("/tags", "Choose the tags for this session's usage reports", &[]),
    builtin("/stickers", "Check Claude Code sticker availability", &[]),
    builtin("/radio", "Listen to Claude FM lo-fi radio", &[]),
];

const UNLISTED_COMMANDS: &[SlashCommand] = &[
    builtin("/access", "View the verification programs your account is in", &[]),
    builtin("/design-consent", "Grant Claude agent access to your Design projects", &[]),
    builtin("/design-revoke", "Revoke Claude agent access to your Design projects", &[]),
    builtin("/pro-trial-expired", "Options shown when the Pro plan Claude Code trial has ended", &[]),
    builtin("/project", "Set the claude.ai Project for this session's usage reports", &[]),
    builtin("/restart", "Restart Claude Code and keep this session", &["update"]),
    builtin(
        "/wellbeing",
        "Configure optional break reminders and quiet-hours nudges",
        &["breaks", "break-reminder", "downtime"],
    ),
    builtin(
        "/pause-memory",
        "Pause account memory and local auto-memory for this session (run again to turn both back on)",
        &["memory-pause", "toggle-memory"],
    ),
    builtin("/use-case", "Choose the Life Sciences use case that applies to your requests", &[]),
    builtin("/vim", "Toggle between Vim and Normal editing modes", &[]),
];

fn registered_tables() -> [&'static [SlashCommand]; 8] {
    [
        SLASH_COMMANDS,
        HIDDEN_COMMANDS,
        GATED_COMMANDS,
        UNLISTED_COMMANDS,
        std::slice::from_ref(&HEAPDUMP),
        std::slice::from_ref(&EXTRA_USAGE),
        std::slice::from_ref(&PASSES),
        std::slice::from_ref(&SESSION_COMMAND),
    ]
}

pub(crate) fn registry_row(name: &str) -> Option<&'static SlashCommand> {
    registered_tables().into_iter().flatten().find(|cmd| cmd.name.strip_prefix('/') == Some(name))
}

pub(crate) fn is_hidden_command(name: &str) -> bool {
    hidden_commands().iter().any(|cmd| cmd.name.strip_prefix('/') == Some(name))
}

pub(crate) fn command_description(cmd: &SlashCommand) -> String {
    slash_description(cmd, "")
}

fn registered(spelled: &str) -> Option<&'static SlashCommand> {
    registered_tables().into_iter().flatten().find(|cmd| {
        cmd.name.strip_prefix('/') == Some(spelled) || cmd.aliases.contains(&spelled)
    })
}

pub fn canonical(spelled: &str) -> &str {
    registered(spelled).map_or(spelled, |cmd| cmd.name.trim_start_matches('/'))
}

pub fn builtin_command(spelled: &str) -> bool {
    registered(spelled).is_some_and(|cmd| cmd.in_table)
}

pub fn headless_refused(spelled: &str) -> bool {
    registered(spelled).is_some_and(|cmd| !cmd.headless)
}

pub const ULTRAPLAN_TIME_ESTIMATE: &str = "a few minutes";
pub const CLOUD_SESSION_DOCS: &str = "https://code.claude.com/docs/en/claude-code-on-the-web";
pub const SLACK_APP_URL: &str = "https://slack.com/marketplace/A08SF47R6P4-claude";
pub const GITHUB_APP_URL: &str = "https://github.com/apps/claude";
pub const SLACK_APP_OPENED: &str = "Opening Slack app installation page in browser\u{2026}";

pub fn slack_app_failed() -> String {
    format!("Couldn't open browser. Visit: {SLACK_APP_URL}")
}

pub fn slack_app_text(opened: bool) -> String {
    if opened {
        SLACK_APP_OPENED.to_string()
    } else {
        slack_app_failed()
    }
}

pub fn ultraplan_description() -> String {
    format!(
        "Draft an editable plan in a cloud session ({ULTRAPLAN_TIME_ESTIMATE}) \u{b7} See {CLOUD_SESSION_DOCS}"
    )
}

pub fn open_gated_commands() -> impl Iterator<Item = &'static SlashCommand> {
    GATED_COMMANDS.iter().filter(|cmd| match cmd.name {
        // The menu row needs an explicit rollout answer; the advisor beta
        // itself rides the default.
        "/advisor" => matches!(
            crate::config::growthbook_feature("tengu_sage_compass2")
                .and_then(|value| value.get("enabled").and_then(serde_json::Value::as_bool)),
            Some(true)
        ),
        "/import" => matches!(
            crate::config::growthbook_feature("tengu_import"),
            Some(serde_json::Value::Bool(true))
        ),
        "/auto-mode-setup" => auto_mode_setup_listed(),
        "/tags" => crate::spend_tags::listed(),
        // `availability: ["claude-ai", "console-profile"]`, `isEnabled:
        // bt() || ezt()` and the cloud-session `policyGate`.
        "/remote-env" | "/teleport" => crate::oauth::load().is_some(),
        "/remote-control" => crate::cloud::remote_control_command_listed(),
        "/skill-doctor" => listed_skill("skill-doctor"),
        "/ultrareview" => crate::ultrareview::available(),
        "/upgrade" => crate::account_commands::upgrade_enabled(),
        "/usage-credits" => crate::usage_credits::enabled(),
        "/privacy-settings" => crate::account_commands::privacy_enabled(),
        "/rate-limit-options" => crate::tools::remote_trigger::claude_ai_subscriber(),
        "/web-setup" => {
            crate::tools::remote_trigger::claude_ai_subscriber()
                && web_setup_enabled()
                && crate::policy_limits::command_gate_allows("allow_remote_sessions")
        }
        "/chrome" => crate::chrome::command_available(),
        "/claude-in-chrome" => crate::chrome::skill::enabled(),
        "/claude-approvals" => crate::skills::bundled_listed("claude-approvals"),
        "/setup-claude" => crate::skills::bundled_listed("setup-claude"),
        "/explain-usage" => crate::skills::bundled_listed("explain-usage"),
        "/eval-builder" => crate::skills::bundled_listed("eval-builder"),
        "/claude-code-docs" => crate::skills::bundled_listed("claude-code-docs"),
        "/desktop" => {
            crate::desktop_launch::available()
                && (crate::tools::remote_trigger::claude_ai_subscriber() || crate::desktop_launch::api_account_session())
        }
        "/stop" => crate::bg_rv::background_session(),
        "/passes" => crate::account_commands::passes_listed(),
        "/install-github-app" => install_github_app_enabled(),
        "/install-slack-app" => crate::tools::remote_trigger::claude_ai_subscriber(),
        "/ultraplan" => ultraplan_enabled(),
        "/autofix-pr" => autofix_pr_available(),
        // The schedule skill rides its own bundled-availability gate.
        "/schedule" | "/routines" => listed_skill("schedule"),
        "/cloud-plugins" => cloud_plugins_enabled(),
        "/setup-bedrock" => setup_listed("CLAUDE_CODE_USE_BEDROCK"),
        "/setup-vertex" => setup_listed("CLAUDE_CODE_USE_VERTEX"),
        "/artifacts" => crate::tools::artifact::enabled(),
        "/brief" => brief_command_enabled(),
        // Always registered (`requires: {ink: true}` only).
        "/daemon" => false,
        "/voice" => voice_command_enabled(),
        "/design-login" => design_login_enabled(),
        "/doctor" => doctor_command_enabled(),
        "/scroll-speed" => crate::tui::scroll_speed::command_enabled(),
        "/stickers" | "/radio" => builtin_running("cc-plugin-promos"),
        _ => true,
    })
}

pub fn builtin_running(name: &str) -> bool {
    let Some(built) = crate::plugin_market::builtin::find(name) else {
        return false;
    };
    built.is_available(true)
        && builtin_switched_on(&crate::config::setting_by_source("enabledPlugins"), &built.id(), built.default_enabled)
}

fn builtin_switched_on(sources: &[(String, serde_json::Value)], id: &str, default: bool) -> bool {
    let said = |policy: bool| {
        sources
            .iter()
            .rev()
            .filter(|(source, _)| (source == "policySettings") == policy)
            .find_map(|(_, table)| table.get(id)?.as_bool())
    };
    said(true).or_else(|| said(false)).unwrap_or(default)
}

pub fn command_is_enabled(name: &str) -> bool {
    match name {
        "/login" => login_command_enabled(),
        "/fast" => crate::fast_mode::available(),
        "/install-github-app" => install_github_app_enabled(),
        "/scroll-speed" => crate::tui::scroll_speed::command_enabled(),
        "/design-login" => design_login_enabled(),
        _ => true,
    }
}

pub fn doctor_command_enabled() -> bool {
    !crate::env_registry::env_bool("DISABLE_DOCTOR_COMMAND")
}

pub fn design_login_enabled() -> bool {
    crate::policy_limits::allowed("allow_design_sync")
        && !crate::config::essential_traffic_only()
        && crate::mcp_login::first_party_provider()
}

pub fn login_command_enabled() -> bool {
    !crate::env_registry::env_bool("DISABLE_LOGIN_COMMAND")
}

pub fn install_github_app_enabled() -> bool {
    let console = crate::mcp_login::first_party_provider()
        && crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|url| !url.is_empty()).is_none_or(|url| {
            reqwest::Url::parse(&url).ok().is_some_and(|url| {
                url.host_str() == Some("api.anthropic.com") && url.port().is_none()
            })
        });
    (crate::oauth::load().is_some() || console)
        && !crate::env_registry::env_bool("DISABLE_INSTALL_GITHUB_APP_COMMAND")
}

pub fn ultraplan_enabled() -> bool {
    crate::config::growthbook_feature("tengu_ultraplan_config")
        .and_then(|value| value.get("enabled").and_then(serde_json::Value::as_bool))
        == Some(true)
        && crate::tools::remote_trigger::claude_ai_subscriber()
}

pub fn autofix_pr_available() -> bool {
    crate::tools::remote_trigger::claude_ai_subscriber()
        && crate::policy_limits::allowed("allow_remote_sessions")
}

pub fn cloud_plugins_enabled() -> bool {
    let flag = |name: &str| crate::config::growthbook_feature(name) == Some(serde_json::Value::Bool(true));
    flag("tengu_violin_wood")
        && flag("tengu_violin_amati")
        && !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_PLUGIN_FORWARDING")
}

fn setup_listed(env: &str) -> bool {
    crate::runtime_env::var(env).is_ok_and(|value| !value.trim().is_empty())
}

pub fn brief_command_enabled() -> bool {
    crate::config::growthbook_feature("tengu_kairos_brief_config")
        .and_then(|value| value.get("enable_slash_command").and_then(serde_json::Value::as_bool))
        == Some(true)
}

pub fn voice_command_enabled() -> bool {
    crate::tools::remote_trigger::claude_ai_subscriber()
        && crate::policy_limits::allowed("allow_voice_mode")
}

fn auto_mode_setup_listed() -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
        return false;
    }
    match crate::config::growthbook_feature("tengu_auto_mode_config") {
        Some(serde_json::Value::Null) | None => {
            crate::env_registry::env_bool("DISABLE_GROWTHBOOK")
                || crate::config::analytics_disabled()
        }
        Some(config) => config.get("envOnboarding") == Some(&serde_json::Value::Bool(true)),
    }
}

pub fn commands_in_menu_order() -> Vec<&'static SlashCommand> {
    let mut cmds: Vec<&'static SlashCommand> = SLASH_COMMANDS.iter().collect();
    cmds.sort_by(|a, b| a.name.cmp(b.name));
    cmds
}

/// `/login` offers to switch accounts only when the session already holds an
/// Anthropic API key (an approved `ANTHROPIC_API_KEY` or the key `/login`
/// stored); a claude.ai sign-in or an `apiKeyHelper` still reads as signing in.
fn login_description(api_key_source: &str) -> Option<&'static str> {
    matches!(api_key_source, "ANTHROPIC_API_KEY" | "/login managed key").then_some("Switch Anthropic accounts")
}

fn session_api_key_source() -> &'static str {
    let helper = crate::config::merged_setting("apiKeyHelper").is_some_and(|value| value.as_str().is_some_and(|text| !text.is_empty()));
    crate::oauth::api_key_source(helper)
}

pub fn slash_description(cmd: &SlashCommand, model_display: &str) -> String {
    match cmd.name {
        "/model" => format!("Switch model (currently {model_display})"),
        "/fast" => format!("Toggle fast mode ({})", crate::fast_mode::session_label()),
        "/remote-control" if crate::bridge::repl::enabled() => "Disconnect Remote Control".to_string(),
        "/login" => login_description(session_api_key_source()).unwrap_or(cmd.description).to_string(),
        // The row names the terminal it would configure.
        "/terminal-setup" => crate::terminal_setup::description(),
        // The row carries the review's duration and cost notes.
        "/ultrareview" => crate::ultrareview::menu_description(),
        "/ultraplan" => ultraplan_description(),
        // The row mentions the referral reward when the cached answer has one.
        "/passes" => crate::account_commands::passes_description().to_string(),
        "/init" => crate::skills::init_description().to_string(),
        "/sandbox" => crate::sandbox_cmd::command_description(),
        "/diff" => crate::tui::diff_command_description().to_string(),
        _ => cmd.description.to_string(),
    }
}

pub fn announced_commands() -> Vec<&'static str> {
    vec![
        "clear",
        "goal",
        "usage",
        "code-review",
        "context",
        "loop",
        "reload-skills",
        "deep-research",
        "design",
        "design-sync",
        "dataviz",
        "update-config",
        "verify",
        "debug",
        "simplify",
        "batch",
        "fewer-permission-prompts",
        "doctor",
        "claude-approvals",
        "explain-usage",
        "setup-claude",
        "schedule",
        "eval-builder",
        "claude-api",
        "claude-code-docs",
        "workflow-authoring",
        "claude-in-chrome",
        "run",
        "run-skill-generator",
        "plugin-authoring",
        "advisor",
        "agents",
        "auto-mode-setup",
        "autocompact",
        "color",
        "config",
        "output-style",
        "effort",
        "fast",
        "focus",
        "heapdump",
        "init",
        "mcp",
        "import",
        "model",
        "__remote-workflow",
        "workflow-launch-exec",
        "reload-plugins",
        "rename",
        "security-review",
        "usage-credits",
        "extra-usage",
        "insights",
        "recap",
        "skill-doctor",
        "design-consent",
        "design-revoke",
        "list-agents",
        "team-onboarding",
    ]
}

fn command_policy(name: &str) -> Option<&'static str> {
    match name {
        "heapdump" => Some("allow_heap_dump"),
        "insights" => Some("allow_insights"),
        "team-onboarding" => Some("allow_team_onboarding"),
        "chrome" => Some("allow_claude_browser_extension"),
        "design-sync" | "design-consent" | "design-revoke" | "design-login" => Some("allow_design_sync"),
        "web-setup" | "autofix-pr" | "remote-env" | "teleport" => Some("allow_remote_sessions"),
        _ => None,
    }
}

pub fn web_setup_enabled() -> bool {
    !crate::config::essential_traffic_only()
        && crate::policy_limits::allowed("allow_remote_sessions")
        && crate::policy_limits::allowed("allow_quick_web_setup")
}

#[derive(Default)]
pub struct ListingGates {
    settings: std::cell::OnceCell<std::sync::Arc<serde_json::Map<String, serde_json::Value>>>,
    workflows: std::cell::OnceCell<bool>,
}

impl ListingGates {
    pub fn settings(&self) -> &serde_json::Map<String, serde_json::Value> {
        self.settings.get_or_init(|| crate::config::skills_settings_shared(&std::env::current_dir().unwrap_or_default()))
    }

    pub fn workflows(&self) -> bool {
        *self.workflows.get_or_init(|| crate::tools::workflows_enabled_in(self.settings()))
    }

    pub fn bundled_listed(&self, name: &str) -> bool {
        crate::skills::bundled_listed_in(name, || self.settings())
    }
}

pub fn listed_skill(name: &str) -> bool {
    listed_skill_in(name, &ListingGates::default())
}

pub fn listed_skill_in(name: &str, gates: &ListingGates) -> bool {
    if name == "plugin-authoring"
        && !crate::config::enabled_builtin_plugins()
            .iter()
            .any(|plugin| *plugin == "cc-plugin-plugin-authoring@builtin")
    {
        return false;
    }
    if command_policy(name).is_some_and(|key| !crate::policy_limits::command_gate_allows(key)) {
        return false;
    }
    let traffic_off = crate::config::essential_traffic_only();
    match name {
        "deep-research" | "workflow-authoring" => !crate::skills::bundled_disabled(gates.settings()) && gates.workflows(),
        "loop" | "claude-api" => crate::skills::bundled_available(name),
        "design" | "design-sync" | "design-consent" | "design-revoke" => !traffic_off,
        "web-setup" => web_setup_enabled(),
        "advisor" => crate::config::advisor_tool_enabled(),
        "import" => matches!(crate::config::growthbook_feature("tengu_import"), Some(serde_json::Value::Bool(true))),
        "skill-doctor" => {
            crate::config::growthbook_feature("tengu_lantern_prism").is_some_and(|value| {
                !matches!(value, serde_json::Value::Null | serde_json::Value::Bool(false))
                    && value != serde_json::json!(0)
                    && value != serde_json::json!("")
            }) || crate::env_registry::env_bool("CLAUDE_CODE_LANTERN_PRISM")
        }
        "heapdump" => crate::config::payload_gate(name),
        "team-onboarding" => crate::builtin_prompts::team_onboarding::enabled(),
        "schedule" | "claude-in-chrome" => crate::skills::bundled_available(name),
        "setup-claude" | "explain-usage" | "eval-builder" | "claude-code-docs" | "cowork-plugin" => gates.bundled_listed(name),
        "usage-credits" | "extra-usage" => crate::usage_credits::enabled(),
        // `isEnabled: cJ`: the keybinding customization release.
        "keybindings-help" => crate::keybindings::released(),
        _ => true,
    }
}

pub fn announced_slash(cwd: &Path) -> Vec<String> {
    announced_slash_in(cwd, &ListingGates::default())
}

pub fn announced_slash_in(cwd: &Path, gates: &ListingGates) -> Vec<String> {
    let mut slash: Vec<String> = load_custom_skills(cwd)
        .iter()
        .map(|skill| skill.name.clone())
        .collect();
    let settings = crate::config::skills_settings_shared(cwd);
    slash.extend(
        load_custom_commands(cwd)
            .iter()
            .map(|command| command.name.trim_start_matches('/').to_string()),
    );
    slash.push("compact".to_string());
    // Every plugin command — model-hidden or not — is typable as
    // `/plugin:command`, and they precede the catalog.
    crate::skills::for_each_plugin(cwd, |components| {
        slash.extend(components.markdown("commands").into_values().map(|stem| format!("{}:{stem}", components.name)));
    });
    // Then the plugin skills, in the registry's own order.
    for skill in crate::skills::discover(cwd) {
        if skill.name.contains(':') && !slash.iter().any(|existing| existing == &skill.name) {
            slash.push(skill.name);
        }
    }
    let restricted: std::collections::HashSet<String> = crate::skills::discover(cwd)
        .into_iter()
        .filter(|skill| !skill.user_invocable)
        .map(|skill| skill.name)
        .collect();
    slash.retain(|name| !restricted.contains(name));
    // The commands mods registered (`$.command.register`), unless hidden.
    slash.extend(crate::mods::registered_commands().iter().filter(|command| !command.is_hidden()).map(|command| command.name().to_string()));
    let bundled_off = crate::skills::bundled_disabled(&settings);
    let workflows_off = !gates.workflows();
    let restrict_rollouts = crate::config::essential_traffic_only()
        || crate::config::accessible_partial_disk_cache();
    slash.extend(
        announced_commands()
            .into_iter()
            .filter(|name| {
                !(bundled_off && DISABLE_BUNDLED_HIDES.contains(name))
                    && !(*name == "doctor" && !doctor_command_enabled())
                    && !((workflows_off || bundled_off) && matches!(*name, "workflow-authoring" | "deep-research"))
                    // The gated commands follow their own predicates in every
                    // traffic mode; the design commands leave only when
                    // rollouts are restricted.
                    && !(*name == "claude-approvals" && !gates.bundled_listed(name))
                    && !(matches!(*name, "advisor" | "import" | "skill-doctor" | "schedule" | "claude-in-chrome" | "usage-credits" | "extra-usage" | "setup-claude" | "explain-usage" | "eval-builder" | "claude-code-docs" | "loop" | "claude-api" | "workflow-authoring") && !listed_skill_in(name, gates))
                    && !(restrict_rollouts
                        && matches!(*name, "design" | "design-sync" | "design-consent" | "design-revoke"))
            })
            .map(str::to_string),
    );
    // Each connected server contributes its prompts, then its invocable skills.
    let mut prompts = crate::mcp::prompts::commands();
    let mut mcp_skills = crate::mcp::skills::commands();
    for server in crate::mcp::prompts::publication_order() {
        slash.extend(prompts.iter().filter(|command| command.server == server).map(|command| command.name.clone()));
        slash.extend(mcp_skills.iter().filter(|skill| skill.server == server && skill.user_invocable).map(|skill| skill.name.clone()));
        prompts.retain(|command| command.server != server);
        mcp_skills.retain(|skill| skill.server != server);
    }
    slash.extend(prompts.into_iter().map(|command| command.name));
    slash.extend(mcp_skills.into_iter().filter(|skill| skill.user_invocable).map(|skill| skill.name));
    let mut seen = std::collections::HashSet::new();
    slash.retain(|name| seen.insert(name.clone()));
    slash
}

pub const DISABLE_BUNDLED_HIDES: [&str; 14] = [
    "design-sync",
    "claude-in-chrome",
    "dataviz",
    "update-config",
    "verify",
    "debug",
    "batch",
    "code-review",
    "simplify",
    "fewer-permission-prompts",
    "loop",
    "claude-api",
    "run",
    "run-skill-generator",
];

pub const BUILTIN_SKILLS: &[&str] = &[    "deep-research",
    "design",
    "design-sync",
    "dataviz",
    "update-config",
    "verify",
    "debug",
    "code-review",
    "simplify",
    "batch",
    "fewer-permission-prompts",
    "doctor",
    "claude-approvals",
    "cowork-plugin",
    "explain-usage",
    "setup-claude",
    "loop",
    "schedule",
    "eval-builder",
    "claude-api",
    "claude-code-docs",
    "workflow-authoring",
    "claude-in-chrome",
    "run",
    "run-skill-generator",
    "plugin-authoring",
];

#[derive(Debug, Clone)]
pub struct CustomSkill {
    pub name: String,
    pub description: String,
    pub source: PathBuf,
    pub scope: CommandScope,
}

pub fn load_custom_skills(cwd: &Path) -> Vec<CustomSkill> {
    let roots = std::iter::once((config::config_dir().join("skills"), CommandScope::User))
        .chain(config::project_kind_dirs(cwd, "skills").into_iter().map(|root| (root, CommandScope::Project)))
        .chain(crate::dynamic_skills::roots().into_iter().map(|root| (root, CommandScope::Project)));
    let mut out = Vec::new();
    for (root, scope) in roots {
        let mut found = Vec::new();
        collect_skills(&root, scope, &mut found);
        found.sort_by(|a: &CustomSkill, b: &CustomSkill| a.name.cmp(&b.name));
        for skill in found {
            if !out.iter().any(|existing: &CustomSkill| existing.name == skill.name) {
                out.push(skill);
            }
        }
    }
    out
}

fn collect_skills(root: &Path, scope: CommandScope, out: &mut Vec<CustomSkill>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_file = path.join("SKILL.md");
        let Ok(text) = std::fs::read_to_string(&skill_file) else {
            continue;
        };
        if crate::agent_import::frontmatter::refuse_over_limits(&skill_file, &text) {
            continue;
        }
        let (front, body) = split_frontmatter(&text);
        // The session addresses a skill by its directory name; a frontmatter
        // `name` does not rename it.
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        if !crate::name_rule::offered(&name) {
            crate::name_rule::refuse(&name, "is not offered");
            continue;
        }
        let description = front
            .iter()
            .find(|(key, _)| key == "description")
            .map(|(_, value)| value.clone())
            .or_else(|| {
                body.lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(|line| line.to_string())
            })
            .unwrap_or_default();
        out.push(CustomSkill {
            name,
            description,
            source: skill_file,
            scope,
        });
    }
}

pub fn plugin_commands(cwd: &Path) -> Vec<CustomCommand> {
    static SNAPSHOT: crate::listing_watch::Memo<Vec<CustomCommand>> = crate::listing_watch::Memo::new();
    SNAPSHOT.get(cwd, || read_plugin_commands(cwd))
}

fn read_plugin_commands(cwd: &Path) -> Vec<CustomCommand> {
    use std::collections::BTreeMap;
    let mut out = Vec::new();
    crate::skills::for_each_plugin(cwd, |components| {
        let plugin = components.name;
        let mut found: BTreeMap<String, CustomCommand> = BTreeMap::new();
        for (path, stem) in components.markdown("commands") {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if crate::agent_import::frontmatter::refuse_over_limits(&path, &text) {
                continue;
            }
            let full = format!("{plugin}:{stem}");
            if !crate::name_rule::offered(&full) {
                crate::name_rule::refuse(&full, "is not offered");
                continue;
            }
            let (front, body) = split_frontmatter(&text);
            // A model-hidden command is typable but never listed for the model.
            if front
                .iter()
                .any(|(k, v)| k == "disable-model-invocation" && v.trim() == "true")
            {
                continue;
            }
            let description = front
                .iter()
                .find(|(k, _)| k == "description")
                .map(|(_, v)| v.clone())
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    body.lines()
                        .map(str::trim)
                        .find(|line| !line.is_empty())
                        .map(str::to_string)
                })
                .map(|text| {
                    let text = text.trim().trim_matches('"').trim();
                    text.split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;")
                })
                .unwrap_or_default();
            found.insert(
                stem.clone(),
                CustomCommand {
                    name: format!("/{plugin}:{stem}"),
                    description,
                    prompt: body,
                    allowed_tools: front
                        .iter()
                        .find(|(k, _)| k == "allowed-tools" || k == "allowedTools")
                        .map(|(_, v)| v.clone()),
                    disallowed_tools: front
                        .iter()
                        .find(|(k, _)| k == "disallowed-tools" || k == "disallowedTools")
                        .map(|(_, v)| v.clone()),
                    model: front.iter().find(|(k, _)| k == "model").map(|(_, v)| v.clone()),
                    source: path,
                    scope: CommandScope::Plugin,
                    plugin_repository: Some(components.id.to_string()),
                    disable_model_invocation: false,
                    workflow: false,
                },
            );
        }
        out.extend(found.into_values());
    });
    out
}

pub fn dispatchable_commands(cwd: &Path) -> Vec<CustomCommand> {
    let mut commands = load_custom_commands(cwd);
    commands.extend(plugin_commands(cwd));
    commands
}

pub fn load_custom_commands(cwd: &Path) -> Vec<CustomCommand> {
    static SNAPSHOT: crate::listing_watch::Memo<Vec<CustomCommand>> = crate::listing_watch::Memo::new();
    let mut commands = SNAPSHOT.get(cwd, || read_custom_commands(cwd));
    let workflows = crate::workflow::saved_slash_commands(cwd);
    if workflows.is_empty() { return commands; }
    let skills = crate::skills::discover(cwd);
    let mut reserved: std::collections::HashSet<_> = commands.iter().map(|cmd| cmd.name.as_str()).collect();
    let mut aliases = std::collections::HashSet::new();
    for cmd in SLASH_COMMANDS.iter().chain(GATED_COMMANDS.iter()) {
        reserved.insert(cmd.name);
        aliases.extend(cmd.aliases.iter().copied());
    }
    for skill in &skills {
        aliases.insert(skill.name.as_str());
        if let Some(front) = skill.front_name.as_deref() { aliases.insert(front); }
    }
    let keep: Vec<_> = workflows.iter().map(|workflow| {
        !aliases.contains(workflow.name.trim_start_matches('/')) && reserved.insert(workflow.name.as_str())
    }).collect();
    commands.extend(workflows.into_iter().zip(keep).filter_map(|(workflow, keep)| keep.then_some(workflow)));
    commands
}

fn read_custom_commands(cwd: &Path) -> Vec<CustomCommand> {
    if config::safe_mode() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let roots = std::iter::once((config::config_dir().join("commands"), CommandScope::User))
        .chain(
            config::project_kind_dirs(cwd, "commands")
                .into_iter()
                .chain(config::added_folder_config_dirs().into_iter().map(|dir| dir.join(".claude").join("commands")))
                .map(|root| (root, CommandScope::Project)),
        );
    for (root, scope) in roots {
        let mut found = Vec::new();
        collect_commands(&root, &root, scope, &mut found);
        found.retain(|command: &CustomCommand| !crate::added_folder_roots::withheld(&command.source));
        found.sort_by(|a: &CustomCommand, b: &CustomCommand| a.name.cmp(&b.name));
        // Earlier roots shadow later roots with the same command name.
        for command in found {
            if !out.iter().any(|c: &CustomCommand| c.name == command.name) {
                out.push(command);
            }
        }
    }
    let project_start = out.partition_point(|command| command.scope == CommandScope::User);
    out[project_start..].sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn collect_commands(root: &Path, dir: &Path, scope: CommandScope, out: &mut Vec<CustomCommand>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_commands(root, &path, scope, out);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if crate::agent_import::frontmatter::refuse_over_limits(&path, &text) {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let mut name = rel
            .with_extension("")
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(":");
        if name.is_empty() {
            continue;
        }
        if !crate::name_rule::offered(&name) {
            crate::name_rule::refuse(&name, "is not offered");
            continue;
        }
        name = format!("/{name}");
        let (front, body) = split_frontmatter(&text);
        let description = front
            .iter()
            .find(|(k, _)| k == "description")
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
            .or_else(|| {
                body.lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(|line| line.to_string())
            })
            .unwrap_or_else(|| format!("Custom command from {}", path.display()));
        let allowed_tools = front
            .iter()
            .find(|(k, _)| k == "allowed-tools" || k == "allowedTools")
            .map(|(_, v)| v.clone());
        let disallowed_tools = front
            .iter()
            .find(|(k, _)| k == "disallowed-tools" || k == "disallowedTools")
            .map(|(_, v)| v.clone());
        let model = front
            .iter()
            .find(|(k, _)| k == "model")
            .map(|(_, v)| v.clone());
        let disable_model_invocation = front.iter().any(|(k, v)| k == "disable-model-invocation" && v == "true");
        out.push(CustomCommand {
            name,
            description,
            prompt: body,
            allowed_tools,
            disallowed_tools,
            model,
            source: path,
            scope,
            plugin_repository: None,
            disable_model_invocation,
            workflow: false,
        });
    }
}

fn split_frontmatter(text: &str) -> (Vec<(String, String)>, String) {
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return (Vec::new(), String::new());
    };
    if first.trim() != "---" {
        return (Vec::new(), text.to_string());
    }
    let mut front = Vec::new();
    let mut end = first.len();
    for line in lines {
        end += line.len();
        if line.trim() == "---" {
            return (front, text[end..].trim_start_matches(crate::session_title::js_space).to_string());
        }
        if let Some((k, v)) = line.split_once(':') {
            front.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    (front, String::new())
}

pub fn expand(command: &CustomCommand, text: &str, args: &str, env: &crate::skills::SlashEnv<'_>) -> Result<String, String> {
    if command.workflow {
        return Ok(workflow_prompt(command, args));
    }
    let site = crate::skill_vars::Site { cwd: env.cwd, session_id: env.session_id, model: env.model, effort: env.effort };
    crate::skill_vars::render_file(&command.source, text, &command.prompt, args, None, command.scope == CommandScope::Plugin, &site)
}

pub(crate) fn workflow_prompt(command: &CustomCommand, args: &str) -> String {
    let name = serde_json::Value::String(command.name.trim_start_matches('/').into());
    let args = args.trim_matches(crate::session_title::js_space);
    let mut body = format!("{}\n\nInvoke: Workflow({{ name: {name}", command.prompt);
    if !args.is_empty() {
        body.push_str(", args: ");
        body.push_str(&serde_json::Value::String(args.into()).to_string());
    }
    body.push_str(" })");
    if crate::skills::bundled_listed("workflow-authoring") {
        body.push_str("\n\nIf the user asks you to modify this workflow or write a new script, load the `workflow-authoring` skill first.");
    }
    body
}

pub fn granted_tools(command: &CustomCommand, cwd: &Path) -> Vec<String> {
    let rules = command.allowed_tools.as_ref()
        .map(|value| crate::agents::rule_list(&serde_json::json!(value))).unwrap_or_default();
    crate::skills::expand_granted_tools(command.name.trim_start_matches('/'), rules, Some(&command.source), command.scope == CommandScope::Plugin, None, cwd)
}

pub fn find_custom<'a>(commands: &'a [CustomCommand], name: &str) -> Option<&'a CustomCommand> {
    let name = if name.starts_with('/') {
        name.to_string()
    } else {
        format!("/{name}")
    };
    commands.iter().find(|c| c.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_commands_and_skills_over_the_frontmatter_limits_do_not_load() {
        use crate::agent_import::frontmatter::{files_over_limits, fixtures, LIMIT};
        let root = std::env::temp_dir().join(format!("command-limits-{}", uuid::Uuid::new_v4()));
        let aliased = format!("---\n{}---\nBody\n", fixtures::alias_bomb());
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("fits.md"), fixtures::sized(LIMIT)).unwrap();
        std::fs::write(root.join("nested").join("big.md"), fixtures::sized(LIMIT + 1)).unwrap();
        std::fs::write(root.join("aliased.md"), &aliased).unwrap();
        let commands = |scope| {
            let mut found = Vec::new();
            collect_commands(&root, &root, scope, &mut found);
            let mut names: Vec<String> = found.into_iter().map(|command| command.name).collect();
            names.sort();
            names
        };
        assert_eq!(commands(CommandScope::Project), ["/fits"]);
        let over = files_over_limits();
        assert!(over.contains(&root.join("nested").join("big.md")), "{over:?}");
        assert!(over.contains(&root.join("aliased.md")), "{over:?}");
        assert_eq!(commands(CommandScope::User), ["/fits"]);

        let skills_root = root.join("skills");
        for (name, text) in [("fits", fixtures::sized(LIMIT)), ("big", fixtures::sized(LIMIT + 1)), ("aliased", aliased)] {
            std::fs::create_dir_all(skills_root.join(name)).unwrap();
            std::fs::write(skills_root.join(name).join("SKILL.md"), text).unwrap();
        }
        let skills = |scope| {
            let mut found = Vec::new();
            collect_skills(&skills_root, scope, &mut found);
            let mut names: Vec<String> = found.into_iter().map(|skill| skill.name).collect();
            names.sort();
            names
        };
        assert_eq!(skills(CommandScope::Project), ["fits"]);
        assert!(files_over_limits().contains(&skills_root.join("big").join("SKILL.md")));
        assert_eq!(skills(CommandScope::User), ["fits"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn login_offers_to_switch_accounts_only_for_a_session_holding_an_api_key() {
        assert_eq!(login_description("ANTHROPIC_API_KEY"), Some("Switch Anthropic accounts"));
        assert_eq!(login_description("/login managed key"), Some("Switch Anthropic accounts"));
        assert_eq!(login_description("apiKeyHelper"), None);
        assert_eq!(login_description("none"), None);
        let login = SLASH_COMMANDS.iter().find(|command| command.name == "/login").expect("/login is registered");
        assert_eq!(login.description, "Sign in with your Anthropic account");
    }

    #[test]
    fn deep_research_starts_only_when_the_person_runs_it() {
        assert!(SLASH_COMMANDS.iter().any(|command| command.name == "/deep-research"));
        let listed = crate::skills::entries(&crate::skills::discover(&std::env::temp_dir()), &[]);
        assert!(!listed.iter().any(|entry| entry.name == "deep-research"), "{:?}", listed.iter().map(|entry| &entry.name).collect::<Vec<_>>());
        assert!(crate::skills::SKILL_TOOL_BLOCKED.contains(&"deep-research"));
    }

    #[test]
    fn the_model_is_told_to_put_the_review_level_first_and_use_max_only_when_asked() {
        let listed = crate::skills::entries(&crate::skills::discover(&std::env::temp_dir()), &[]);
        let review = listed.iter().find(|entry| entry.name == "code-review").expect("code-review is listed to the model");
        assert!(review.description.contains(" at the effort level given first, before any target (low|medium|high|xhigh|max: from few high-confidence findings to many, some uncertain); with no level given, it reuses the level you typed last."), "{}", review.description);
        assert!(review.description.ends_with(" - Use the max level only when the user, or instructions such as CLAUDE.md or a skill, explicitly ask for it, never on your own judgment: it is the costliest level and starts many reviewer subagents."), "{}", review.description);
    }

    #[test]
    fn the_code_review_hint_offers_ultra_while_the_review_is_rolled_out() {
        const CHILD: &str = "CLAUDE_TEST_CODE_REVIEW_HINT";
        let hint = || SLASH_COMMANDS.iter().find(|command| command.name == "/code-review").and_then(SlashCommand::argument_hint).unwrap_or_default();
        if let Some(expect) = crate::runtime_env::var_os(CHILD) {
            assert!(!crate::ultrareview::available(), "the cloud-session rollout is off in the child");
            assert_eq!(hint().contains("|ultra]"), expect == "ultra", "{}", hint());
            return;
        }
        for (cached, expect) in [(true, "ultra"), (false, "plain")] {
            let root = std::env::temp_dir().join(format!("code-review-hint-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join("config")).unwrap();
            let features = if cached { serde_json::json!({"tengu_review_bughunter_config": {"enabled": true}}) } else { serde_json::json!({}) };
            std::fs::write(root.join("config/.claude.json"), serde_json::json!({"cachedGrowthBookFeatures": features}).to_string()).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "commands::tests::the_code_review_hint_offers_ultra_while_the_review_is_rolled_out"])
                .env_clear()
                .env("PATH", crate::runtime_env::var_os("PATH").unwrap_or_default())
                .env("HOME", &root)
                .env("CLAUDE_CONFIG_DIR", root.join("config"))
                .env("CLAUDE_CODE_OAUTH_TOKEN", "test-token")
                .env(CHILD, expect)
                .current_dir(&root)
                .status()
                .unwrap();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "{expect}");
        }
    }

    #[test]
    fn you_should_know_requires_opt_in_and_policy_can_still_block_it() {
        let built = crate::plugin_market::builtin::find("cc-plugin-you-should-know").unwrap();
        let id = built.id();
        let source = |name: &str, on| (name.to_owned(), serde_json::json!({(id.clone()):on}));
        assert!(!builtin_switched_on(&[], &id, built.default_enabled));
        assert!(builtin_switched_on(&[source("userSettings", true)], &id, built.default_enabled));
        assert!(!builtin_switched_on(&[source("policySettings", false), source("userSettings", true)], &id, built.default_enabled));
    }

    #[test]
    fn stickers_and_radio_come_with_the_promos_plugin() {
        assert!(!SLASH_COMMANDS.iter().any(|command| matches!(command.name, "/stickers" | "/radio")));
        assert!(GATED_COMMANDS.iter().any(|command| command.name == "/stickers"));
        let id = "cc-plugin-promos@builtin";
        let source = |name: &str, on: bool| {
            (name.to_string(), serde_json::Value::Object([(id.to_string(), serde_json::Value::Bool(on))].into_iter().collect()))
        };
        assert!(builtin_switched_on(&[], id, true));
        assert!(!builtin_switched_on(&[source("userSettings", false)], id, true));
        assert!(builtin_switched_on(&[source("userSettings", false), source("localSettings", true)], id, true));
        assert!(!builtin_switched_on(&[source("policySettings", false), source("localSettings", true)], id, true));
    }

    #[test]
    fn the_new_commands_carry_the_reference_wording() {
        let rows: Vec<(&str, &str, &[&str])> = GATED_COMMANDS
            .iter()
            .map(|command| (command.name, command.description, command.aliases))
            .collect();
        let row = |name: &str| {
            rows.iter()
                .find(|(row, _, _)| *row == name)
                .copied()
                .unwrap_or_else(|| panic!("{name} is not registered"))
        };
        assert_eq!(
            row("/install-github-app"),
            (
                "/install-github-app",
                "Set up Claude GitHub Actions for a repository",
                &[][..]
            )
        );
        assert_eq!(row("/install-slack-app").1, "Install the Claude Slack app");
        assert_eq!(
            row("/install-slack-app").2,
            &[] as &[&str],
            "the slack command has no alias"
        );
        assert_eq!(row("/autofix-pr").1, "Monitor and autofix any issues with the current PR");
        assert_eq!(row("/schedule").1, "Create and manage scheduled tasks that run in the cloud");
        assert_eq!(row("/schedule").2, &["routines"][..]);
        assert_eq!(
            row("/cloud-plugins").1,
            "Choose whether cloud sessions use the plugins enabled on this machine"
        );
        assert_eq!(row("/artifacts").1, "Browse your published and shared artifacts");
        assert_eq!(row("/brief").1, "Toggle brief-only mode");
        assert_eq!(row("/daemon").1, "Manage background services and routines");
        assert_eq!(row("/voice").1, "Toggle voice mode");
    }

    #[test]
    fn ultraplan_names_its_duration_and_the_docs_page() {
        assert_eq!(ULTRAPLAN_TIME_ESTIMATE, "a few minutes");
        assert_eq!(CLOUD_SESSION_DOCS, "https://code.claude.com/docs/en/claude-code-on-the-web");
        assert_eq!(
            ultraplan_description(),
            "Draft an editable plan in a cloud session (a few minutes) \u{b7} See https://code.claude.com/docs/en/claude-code-on-the-web"
        );
    }

    #[test]
    fn the_slack_command_names_its_marketplace_page() {
        assert_eq!(SLACK_APP_URL, "https://slack.com/marketplace/A08SF47R6P4-claude");
        assert_eq!(slack_app_text(true), "Opening Slack app installation page in browser\u{2026}");
        assert_eq!(
            slack_app_text(false),
            "Couldn't open browser. Visit: https://slack.com/marketplace/A08SF47R6P4-claude"
        );
        assert_eq!(GITHUB_APP_URL, "https://github.com/apps/claude");
    }

    #[test]
    fn every_new_row_resolves_its_gate() {
        let listed: Vec<&str> = open_gated_commands().map(|command| command.name).collect();
        for name in [
            "/install-github-app",
            "/install-slack-app",
            "/ultraplan",
            "/autofix-pr",
            "/schedule",
            "/cloud-plugins",
            "/setup-bedrock",
            "/setup-vertex",
            "/artifacts",
            "/brief",
            "/daemon",
            "/voice",
        ] {
            let expected = GATED_COMMANDS
                .iter()
                .any(|command| command.name == name)
                && match name {
                    "/install-github-app" => install_github_app_enabled(),
                    "/install-slack-app" => crate::tools::remote_trigger::claude_ai_subscriber(),
                    "/ultraplan" => ultraplan_enabled(),
                    "/autofix-pr" => autofix_pr_available(),
                    "/schedule" => listed_skill("schedule"),
                    "/cloud-plugins" => cloud_plugins_enabled(),
                    "/setup-bedrock" => setup_listed("CLAUDE_CODE_USE_BEDROCK"),
                    "/setup-vertex" => setup_listed("CLAUDE_CODE_USE_VERTEX"),
                    "/artifacts" => crate::tools::artifact::enabled(),
                    "/brief" => brief_command_enabled(),
                    "/daemon" => false,
                    "/voice" => voice_command_enabled(),
                    _ => unreachable!(),
                };
            assert_eq!(listed.contains(&name), expected, "{name}");
        }
    }
}
