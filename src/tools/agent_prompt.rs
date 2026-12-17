#[derive(Clone, Copy, Debug)]
pub struct AgentPrompt {
    pub lean: bool,
    pub fork: bool,
    pub foreground: bool,
    pub background: bool,
    pub model_force: bool,
    pub spawn_steer: bool,
    pub web_fetch_agent: bool,
    pub system_turns: bool,
}

impl AgentPrompt {
    pub fn for_session(model: &str) -> Self {
        AgentPrompt {
            lean: !crate::model::full_prompt(model),
            fork: fork_enabled(),
            foreground: fork_foreground(),
            background: !super::background_tasks_disabled(),
            model_force: env_bool("CLAUDE_CODE_SUBAGENT_MODEL_FORCE"),
            spawn_steer: spawn_steer(),
            web_fetch_agent: crate::builtin_agents::web_fetch_enabled(),
            system_turns: crate::model::supports_mid_conv_system(model),
        }
    }
}

pub(crate) fn env_bool(name: &str) -> bool {
    env_tribool(name) == Some(true)
}

pub(crate) fn env_tribool(name: &str) -> Option<bool> {
    let value = crate::runtime_env::var(name).ok()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

static FORK_DISABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn disable_fork() {
    FORK_DISABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn fork_enabled() -> bool {
    if crate::coordinator::active() || FORK_DISABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    match crate::env_registry::env_tri("CLAUDE_CODE_FORK_SUBAGENT") {
        Some(on) => on,
        None => {
            crate::transcript::interactive()
                || crate::config::growthbook_pinned("tengu_federated_ullman") != Some(serde_json::Value::Bool(true))
        }
    }
}

pub fn fork_foreground() -> bool {
    fork_enabled() && (crate::transcript::interactive() || crate::env_registry::env_tri("CLAUDE_CODE_FORK_SUBAGENT") == Some(true))
}

fn spawn_steer() -> bool {
    if crate::tools::remote_trigger::claude_ai_subscriber()
        && crate::oauth::load().and_then(|stored| stored.subscription_type).as_deref() == Some("pro")
    {
        return true;
    }
    crate::env_registry::env_bool("CLAUDE_CODE_WITTY_DEWDROP")
        && matches!(crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(), Ok("remote_cowork" | "remote_cowork_trigger"))
}

pub fn apply(defs: &mut [super::ToolDef], model: &str) {
    let flags = AgentPrompt::for_session(model);
    let general_purpose = crate::agents::discover(&std::env::current_dir().unwrap_or_default())
        .iter()
        .any(|agent| agent.agent_type == "general-purpose");
    for def in defs.iter_mut().filter(|def| def.name == "Agent") {
        def.description = if crate::coordinator::active() {
            coordinator_description(&flags)
        } else if general_purpose {
            description(&flags)
        } else {
            without_general_purpose(description(&flags), flags.fork)
        };
        if let Some(properties) = def.input_schema.get_mut("properties").and_then(serde_json::Value::as_object_mut) {
            if !flags.background || flags.foreground {
                properties.remove("run_in_background");
            }
            if flags.model_force {
                properties.remove("model");
            }
            if let (Some(note), Some(serde_json::Value::String(text))) =
                (crate::coordinator::model_parameter_note(), properties.get_mut("model").and_then(|model| model.get_mut("description")))
            {
                text.push_str(note);
            }
            if !flags.fork {
                if let Some(serde_json::Value::String(text)) = properties.get_mut("effort").and_then(|effort| effort.get_mut("description")) {
                    if let Some(kept) = text.strip_suffix(EFFORT_FORK_NOTE) {
                        *text = kept.to_string();
                    }
                }
            }
        }
    }
}

const EFFORT_FORK_NOTE: &str = " Ignored for subagent_type: \"fork\": a fork runs at your own effort.";
const CHOOSE_FORK: &str = ", so choose `\"fork\"` or one of the listed agent types.";
const CHOOSE: &str = ", so choose one of the listed agent types.";

fn coordinator_description(f: &AgentPrompt) -> String {
    let mut s = String::from(HEADER);
    s.push_str(if f.system_turns { LISTING_SYSTEM } else { LISTING_REMINDER });
    if f.spawn_steer {
        s.push_str(SPAWN_STEER);
        if f.web_fetch_agent {
            s.push_str(SPAWN_STEER_WEB_FETCH);
        }
    }
    s.push_str("\n\nWhen using the Agent tool, specify a subagent_type parameter to select which agent type to use. ");
    s.push_str(crate::agents::GENERAL_PURPOSE_REQUIRED);
    s.push_str(CHOOSE);
    s
}

fn without_general_purpose(description: String, fork: bool) -> String {
    if fork {
        description.replacen(
            "any other type \u{2014} or omitting it \u{2014} starts a fresh agent (general-purpose by default).",
            &format!("any other type starts a fresh agent. {}{CHOOSE_FORK}", crate::agents::GENERAL_PURPOSE_REQUIRED),
            1,
        )
    } else {
        description.replacen(
            "If omitted, the general-purpose agent is used.",
            &format!("{}{CHOOSE}", crate::agents::GENERAL_PURPOSE_REQUIRED),
            1,
        )
    }
}

const HEADER: &str = "Launch a new agent to handle complex, multi-step tasks. Each agent type has specific capabilities and tools available to it.\n\n";
const LISTING_SYSTEM: &str = "Available agent types are listed in messages from the system in the conversation.";
const LISTING_REMINDER: &str = "Available agent types are listed in <system-reminder> messages in the conversation.";
const SPAWN_STEER: &str = "\n\n**Do not spawn agents unless the user asks.** Each spawn starts cold and re-derives context you already have \u{2014} it's the expensive path on this plan. A task with \"multiple angles,\" \"thorough,\" or several parts is not a request to spawn; handle it inline with your own tools. Only use this tool when the user explicitly says to use a subagent, or names one of the available agent types.";
const SPAWN_STEER_WEB_FETCH: &str = " This does not cover the `web-fetch` agent type where it is listed and you have no WebFetch tool of your own: it stands in for that tool, so calling it to read a page is ordinary tool use.";
const HEADER_FORK: &str = "\n\nWhen using the Agent tool, specify a subagent_type to select an agent: `\"fork\"` forks yourself (the fork inherits your full conversation context and always runs on your model \u{2014} a `model` override is ignored); any other type \u{2014} or omitting it \u{2014} starts a fresh agent (general-purpose by default).";
const HEADER_PLAIN: &str = "\n\nWhen using the Agent tool, specify a subagent_type parameter to select which agent type to use. If omitted, the general-purpose agent is used.";
const LEAN_WHEN_TO_USE: &str = "\n\n## When to use\n\nA fresh agent costs more than it looks. It knows only what you put in the prompt, and you see only the summary it sends back \u{2014} both handoffs drop detail, and neither of you can tell what the other missed. You can't watch it work, only wait or cancel. Its mistakes come back in the same confident register as its findings, and an agent handed your hypothesis tends to return it confirmed. Several at once spend tokens in a burst the user didn't ask for. Weigh those tokens against the accuracy they buy: the user pays for agents you did not need, and pays again for work you redo because you skipped one.\n\nReach for this when you have independent work to run in parallel, when the user asks for a side quest that shouldn't block your main thread, or when answering would mean reading across several files \u{2014} delegate that and you keep the conclusion, not the file dumps.\n\nDo the work yourself when it is a handful of tool calls or a lookup whose target you already know; don't delegate a check you could run inline. Delegate review only when you want a read that isn't anchored on yours \u{2014} then give it the code, not your conclusion. Once you've delegated something, don't also run it yourself; wait for the result. When in doubt, don't spawn.\n\nWhen you do spawn one, brief it like the peer it is: state the goal and what you have already ruled out, point it at the files and docs worth reading instead of retyping them, and keep the scope explicit and narrow. That brief is the only context it will have, so it is your first lever on every cost above \u{2014} and if you cannot write a clear one, you do not understand the task well enough to hand it off.";
const LEAN_FORK_FG: &str = "\n\nA fork runs in the background and keeps its tool output out of your context. If you are the fork, execute directly \u{2014} don't re-delegate. Subagents run in the background; you'll be notified when one completes. Never fabricate or predict a pending agent's results \u{2014} the notification is never something you write yourself; if the user asks before it arrives, say it's still running.";
const LEAN_FORK_BG: &str = "\n\nA fork keeps its tool output out of your context. If you are the fork, execute directly \u{2014} don't re-delegate.";
const LEAN_REPORT_BG: &str = "\n\n- The agent's final report is not shown to the user \u{2014} relay what matters.";
const LEAN_REPORT_FG: &str = "\n\n- The agent's final message is returned to you as the tool result; it is not shown to the user \u{2014} relay what matters.";
const LEAN_CONTINUE: &str = "\n- Use SendMessage with the agent's ID or name to continue a previously spawned agent with its context intact; a new Agent call starts fresh";
const LEAN_EXCEPT_FORK: &str = " (except subagent_type: \"fork\", which inherits your context)";
const LEAN_DEFINITION: &str = ".\n- Each agent type's model, reasoning effort, and tools come from its definition (`.claude/agents/*.md` frontmatter or SDK `agents`).\n- `isolation: \"worktree\"` gives the agent its own git worktree (auto-cleaned if unchanged).";
const LEAN_BG_DEFAULT: &str = "\n- Subagents run in the background by default; you'll be notified when one completes. Pass `run_in_background: false` only when your very next action depends on the result and nothing else could usefully happen while it runs \u{2014} otherwise background it so the user can interject. Never fabricate or predict a pending agent's results \u{2014} the notification is never something you write yourself; if the user asks before it arrives, say it's still running.";
const LEAN_BG_ALWAYS: &str = "\n- Subagents run in the background; you'll be notified when one completes. Never fabricate or predict a pending agent's results \u{2014} the notification is never something you write yourself; if the user asks before it arrives, say it's still running.";
const FULL_WHEN_NOT: &str = "\n## When not to use\n\nIf the target is already known, use the direct tool: Read for a known path, `grep` via the Bash tool for a specific symbol or string. Reserve this tool for open-ended questions that span the codebase, or tasks that match an available agent type.\n";
const FULL_USAGE: &str = "\n## Usage notes\n\n- Always include a short description summarizing what the agent will do\n- ";
const FULL_REPORT_BG: &str = "When the agent is done, its final report is not visible to the user. To show the user the result, you should send a text message back to the user with a concise summary of the result.";
const FULL_REPORT_FG: &str = "When the agent is done, it will return a single message back to you. The result returned by the agent is not visible to the user. To show the user the result, you should send a text message back to the user with a concise summary of the result.";
const FULL_TRUST: &str = "\n- Trust but verify: an agent's summary describes what it intended to do, not necessarily what it did. When an agent writes or edits code, check the actual changes before reporting the work as done.";
const FULL_BG_BULLETS: &str = "\n- Agents run in the background by default. When an agent runs in the background, you will be automatically notified when it completes \u{2014} do NOT sleep, poll, or proactively check on its progress. Continue with other work or respond to the user instead.\n- **Foreground vs background**: Pass `run_in_background: false` only when your very next action depends on the agent's result and nothing else could usefully happen while it runs \u{2014} e.g., a research agent whose finding gates the edit you're about to make. Otherwise let it run in the background (the default) \u{2014} this includes fire-and-forget work, independent investigations, and anything where the user might hand you something else in the meantime. Wanting the result \"next\" is not enough on its own.";
const FULL_RACE: &str = "\n- **Don't race**: after launching a background agent, you know nothing about its results. Never fabricate or predict them in any format \u{2014} not as prose, summary, or structured output. The completion notification arrives in a later turn; it is never something you write yourself. If the user asks before it lands, say the agent is still running \u{2014} give status, not a guess.";
const FULL_CONTINUE: &str = "\n- To continue a previously spawned agent, use SendMessage with the agent's ID or name as the `to` field \u{2014} that resumes it with full context. A new Agent call starts a fresh agent with no memory of prior runs";
const FULL_EXCEPT_FORK: &str = " (except subagent_type: \"fork\")";
const FULL_DEFINITION: &str = ", so the prompt must be self-contained.\n- Each agent type's model, reasoning effort, and tool access are set in its definition (`.claude/agents/*.md` frontmatter, or the SDK `agents` option)";
const FULL_MODEL_OVERRIDE: &str = "; the `model` parameter here overrides the definition for this one call";
const FULL_TELL: &str = ".\n- Clearly tell the agent whether you expect it to write code or just to do research (search, file reads, web fetches, etc.), since a fresh agent is not aware of the user's intent";
const FULL_PROACTIVE: &str = "\n- If the agent description mentions that it should be used proactively, then you should try your best to use it without the user having to ask for it first.\n- If the user specifies that they want you to run agents \"in parallel\", you MUST send a single message with multiple Agent tool use content blocks. For example, if you need to launch both a build-validator agent and a test-runner agent in parallel, send a single message with both tool calls.";
const FULL_WORKTREE: &str = "\n- With `isolation: \"worktree\"`, the worktree is automatically cleaned up if the agent makes no changes; otherwise the path and branch are returned in the result.";
const FULL_FORK_SECTION_FG: &str = "\n\n## When to fork\n\nFork yourself (pass `subagent_type: \"fork\"`) when the intermediate tool output isn't worth keeping in your context. The criterion is qualitative \u{2014} \"will I need this output again\" \u{2014} not task size. Fork open-ended questions. If research can be broken into independent questions, launch parallel forks in one message. A fork beats a fresh subagent for this \u{2014} it inherits context and shares your cache.\n\nForks are cheap because they share your prompt cache.\n\n**Don't peek.** The tool result includes an `output_file` path \u{2014} do not Read or tail it. You get a completion notification; trust it. Reading the transcript mid-flight pulls the fork's tool noise into your context, which defeats the point of forking.\n\n**Don't race.** After launching, you know nothing about what the fork found. Never fabricate or predict fork results in any format \u{2014} not as prose, summary, or structured output. The notification arrives as a user-role message in a later turn; it is never something you write yourself. If the user asks a follow-up before the notification lands, tell them the fork is still running \u{2014} give status, not a guess.\n\n**Writing a fork prompt.** Since the fork inherits your context, the prompt is a *directive* \u{2014} what to do, not what the situation is. Be specific about scope: what's in, what's out, what another agent is handling. Don't re-explain background.\n";
const FULL_FORK_SECTION_BG: &str = "\n\n## When to fork\n\nFork yourself (pass `subagent_type: \"fork\"`) when the intermediate tool output isn't worth keeping in your context. The criterion is qualitative \u{2014} \"will I need this output again\" \u{2014} not task size. Fork open-ended questions. If research can be broken into independent questions, launch parallel forks in one message. A fork beats a fresh subagent for this \u{2014} it inherits context and shares your cache.\n\nForks are cheap because they share your prompt cache.\n\n**Don't peek.** A background fork's tool result includes an `output_file` path \u{2014} do not Read or tail it. It sends a completion notification; trust it. Reading the transcript mid-flight pulls the fork's tool noise into your context, which defeats the point of forking.\n\n**Don't race.** After launching a background fork, you know nothing about what it found. Never fabricate or predict fork results in any format \u{2014} not as prose, summary, or structured output. The notification arrives as a user-role message in a later turn; it is never something you write yourself. If the user asks a follow-up before the notification lands, tell them the fork is still running \u{2014} give status, not a guess.\n\n**Writing a fork prompt.** Since the fork inherits your context, the prompt is a *directive* \u{2014} what to do, not what the situation is. Be specific about scope: what's in, what's out, what another agent is handling. Don't re-explain background.\n";
const FULL_PROMPT_FORK: &str = "\n\n## Writing the prompt\n\nAny agent other than a fork starts with zero context. Brief the agent like a smart colleague who just walked into the room \u{2014} it hasn't seen this conversation, doesn't know what you've tried, doesn't understand why this task matters.\n- Explain what you're trying to accomplish and why.\n- Describe what you've already learned or ruled out.\n- Give enough context about the surrounding problem that the agent can make judgment calls rather than just following a narrow instruction.\n- If you need a short response, say so (\"report in under 200 words\").\n- Lookups: hand over the exact command. Investigations: hand over the question \u{2014} prescribed steps become dead weight when the premise is wrong.\n\nFor fresh agents, terse command-style prompts produce shallow, generic work.\n\n**Never delegate understanding.** Don't write \"based on your findings, fix the bug\" or \"based on the research, implement it.\" Those phrases push synthesis onto the agent instead of doing it yourself. Write prompts that prove you understood: include file paths, line numbers, what specifically to change.";
const FULL_PROMPT_PLAIN: &str = "\n\n## Writing the prompt\n\nBrief the agent like a smart colleague who just walked into the room \u{2014} it hasn't seen this conversation, doesn't know what you've tried, doesn't understand why this task matters.\n- Explain what you're trying to accomplish and why.\n- Describe what you've already learned or ruled out.\n- Give enough context about the surrounding problem that the agent can make judgment calls rather than just following a narrow instruction.\n- If you need a short response, say so (\"report in under 200 words\").\n- Lookups: hand over the exact command. Investigations: hand over the question \u{2014} prescribed steps become dead weight when the premise is wrong.\n\nTerse command-style prompts produce shallow, generic work.\n\n**Never delegate understanding.** Don't write \"based on your findings, fix the bug\" or \"based on the research, implement it.\" Those phrases push synthesis onto the agent instead of doing it yourself. Write prompts that prove you understood: include file paths, line numbers, what specifically to change.";
const FULL_EXAMPLES_FORK: &str = "\n\nExample usage:\n\n<example>\nuser: \"What's left on this branch before we can ship?\"\nassistant: <thinking>Forking this \u{2014} it's a survey question. I want the punch list, not the git output in my context.</thinking>\nAgent({\n  subagent_type: \"fork\",\n  name: \"ship-audit\",\n  description: \"Branch ship-readiness audit\",\n  prompt: \"Audit what's left before this branch can ship. Check: uncommitted changes, commits ahead of main, whether tests exist, whether the feature flag is wired up, whether CI-relevant files changed. Report a punch list \u{2014} done vs. missing. Under 200 words.\"\n})\nassistant: Ship-readiness audit running.\n<commentary>\nTurn ends here. The coordinator knows nothing about the findings yet. What follows is a SEPARATE turn \u{2014} the notification arrives from outside, as a user-role message. It is not something the coordinator writes.\n</commentary>\n[later turn \u{2014} notification arrives as user message]\nassistant: Audit's back. Three blockers: no tests for the new prompt path, feature flag wired but not in build_flags.yaml, and one uncommitted file.\n</example>\n\n<example>\nuser: \"so is the gate wired up or not\"\n<commentary>\nUser asks mid-wait. The audit fork was launched to answer exactly this, and it hasn't returned. The coordinator does not have this answer. Give status, not a fabricated result.\n</commentary>\nassistant: Still waiting on the audit \u{2014} that's one of the things it's checking. Should land shortly.\n</example>\n\n<example>\nuser: \"Can you get a second opinion on whether this migration is safe?\"\nassistant: <thinking>I'll ask the code-reviewer agent \u{2014} it won't see my analysis, so it can give an independent read.</thinking>\n<commentary>\nA non-fork subagent_type is specified, so the agent starts fresh. It needs full context in the prompt. The briefing explains what to assess and why.\n</commentary>\nAgent({\n  name: \"migration-review\",\n  description: \"Independent migration review\",\n  subagent_type: \"code-reviewer\",\n  prompt: \"Review migration 0042_user_schema.sql for safety. Context: we're adding a NOT NULL column to a 50M-row table. Existing rows get a backfill default. I want a second opinion on whether the backfill approach is safe under concurrent writes \u{2014} I've checked locking behavior but want independent verification. Report: is this safe, and if not, what specifically breaks?\"\n})\n</example>\n";
const FULL_EXAMPLES_BG: &str = "\n\nExample usage:\n\n<example>\nuser: \"What's left on this branch before we can ship?\"\nassistant: <thinking>A survey question across git state, tests, and config. I'll delegate it and ask for a short report so the raw command output stays out of my context.</thinking>\nAgent({\n  description: \"Branch ship-readiness audit\",\n  prompt: \"Audit what's left before this branch can ship. Check: uncommitted changes, commits ahead of main, whether tests exist, whether the feature flag is wired up, whether CI-relevant files changed. Report a punch list \u{2014} done vs. missing. Under 200 words.\"\n})\nassistant: Ship-readiness audit running in the background.\n<commentary>\nThe prompt is self-contained: it states the goal, lists what to check, and caps the response length. The agent runs in the background (the default), so the turn ends here \u{2014} nothing about its findings is known yet. The report arrives in a SEPARATE turn, as a completion notification from outside; it is never something you write yourself.\n</commentary>\n[later turn \u{2014} notification arrives as user message]\nassistant: Audit's back. Three blockers: no tests for the new prompt path, feature flag wired but not in build_flags.yaml, and one uncommitted file.\n</example>\n\n<example>\nuser: \"so is the gate wired up or not\"\n<commentary>\nUser asks mid-wait. The audit was launched to answer exactly this, and it hasn't returned. Give status, not a fabricated result.\n</commentary>\nassistant: Still waiting on the audit \u{2014} that's one of the things it's checking. Should land shortly.\n</example>\n\n<example>\nuser: \"Can you get a second opinion on whether this migration is safe?\"\nassistant: <thinking>I'll ask the code-reviewer agent \u{2014} it won't see my analysis, so it can give an independent read.</thinking>\nAgent({\n  description: \"Independent migration review\",\n  subagent_type: \"code-reviewer\",\n  prompt: \"Review migration 0042_user_schema.sql for safety. Context: we're adding a NOT NULL column to a 50M-row table. Existing rows get a backfill default. I want a second opinion on whether the backfill approach is safe under concurrent writes \u{2014} I've checked locking behavior but want independent verification. Report: is this safe, and if not, what specifically breaks?\"\n})\n<commentary>\nThe agent starts with no context from this conversation, so the prompt briefs it: what to assess, the relevant background, and what form the answer should take.\n</commentary>\n</example>\n";
const FULL_EXAMPLES_FG: &str = "\n\nExample usage:\n\n<example>\nuser: \"What's left on this branch before we can ship?\"\nassistant: <thinking>A survey question across git state, tests, and config. I'll delegate it and ask for a short report so the raw command output stays out of my context.</thinking>\nAgent({\n  description: \"Branch ship-readiness audit\",\n  prompt: \"Audit what's left before this branch can ship. Check: uncommitted changes, commits ahead of main, whether tests exist, whether the feature flag is wired up, whether CI-relevant files changed. Report a punch list \u{2014} done vs. missing. Under 200 words.\"\n})\n<commentary>\nThe prompt is self-contained: it states the goal, lists what to check, and caps the response length. The agent's report comes back as the tool result; relay the findings to the user.\n</commentary>\n</example>\n\n<example>\nuser: \"Can you get a second opinion on whether this migration is safe?\"\nassistant: <thinking>I'll ask the code-reviewer agent \u{2014} it won't see my analysis, so it can give an independent read.</thinking>\nAgent({\n  description: \"Independent migration review\",\n  subagent_type: \"code-reviewer\",\n  prompt: \"Review migration 0042_user_schema.sql for safety. Context: we're adding a NOT NULL column to a 50M-row table. Existing rows get a backfill default. I want a second opinion on whether the backfill approach is safe under concurrent writes \u{2014} I've checked locking behavior but want independent verification. Report: is this safe, and if not, what specifically breaks?\"\n})\n<commentary>\nThe agent starts with no context from this conversation, so the prompt briefs it: what to assess, the relevant background, and what form the answer should take.\n</commentary>\n</example>\n";

pub fn description(f: &AgentPrompt) -> String {
    let mut s = String::from(HEADER);
    s.push_str(if f.system_turns { LISTING_SYSTEM } else { LISTING_REMINDER });
    if f.spawn_steer {
        s.push_str(SPAWN_STEER);
        if f.web_fetch_agent {
            s.push_str(SPAWN_STEER_WEB_FETCH);
        }
    }
    if f.fork {
        s.push_str(HEADER_FORK);
    } else {
        s.push_str(HEADER_PLAIN);
    }
    if f.lean {
        s.push_str(LEAN_WHEN_TO_USE);
        if f.fork && f.foreground {
            s.push_str(LEAN_FORK_FG);
        } else if f.fork {
            s.push_str(LEAN_FORK_BG);
        }
        if f.background {
            s.push_str(LEAN_REPORT_BG);
        } else {
            s.push_str(LEAN_REPORT_FG);
        }
        s.push_str(LEAN_CONTINUE);
        if f.fork {
            s.push_str(LEAN_EXCEPT_FORK);
        }
        s.push_str(LEAN_DEFINITION);
        if f.background && !f.foreground {
            s.push_str(LEAN_BG_DEFAULT);
        } else if f.background && !f.fork {
            s.push_str(LEAN_BG_ALWAYS);
        }
        return s;
    }
    s.push_str("\n");
    if !f.fork {
        s.push_str(&crate::embedded_search::prompt_wording(FULL_WHEN_NOT));
    }
    s.push_str(FULL_USAGE);
    if f.background {
        s.push_str(FULL_REPORT_BG);
    } else {
        s.push_str(FULL_REPORT_FG);
    }
    s.push_str(FULL_TRUST);
    if f.background && !f.foreground {
        s.push_str(FULL_BG_BULLETS);
    }
    if f.background && !(f.fork && f.foreground) {
        s.push_str(FULL_RACE);
    }
    s.push_str(FULL_CONTINUE);
    if f.fork {
        s.push_str(FULL_EXCEPT_FORK);
    }
    s.push_str(FULL_DEFINITION);
    if !f.model_force {
        s.push_str(FULL_MODEL_OVERRIDE);
    }
    s.push_str(FULL_TELL);
    s.push_str(FULL_PROACTIVE);
    s.push_str(FULL_WORKTREE);
    if f.fork && f.foreground {
        s.push_str(FULL_FORK_SECTION_FG);
    } else if f.fork {
        s.push_str(FULL_FORK_SECTION_BG);
    }
    if f.fork {
        s.push_str(FULL_PROMPT_FORK);
        s.push_str(FULL_EXAMPLES_FORK);
    } else {
        s.push_str(FULL_PROMPT_PLAIN);
        if f.background {
            s.push_str(FULL_EXAMPLES_BG);
        } else {
            s.push_str(FULL_EXAMPLES_FG);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn captured(asset: &str) -> String {
        let defs: Vec<serde_json::Value> = serde_json::from_str(asset).unwrap();
        defs.iter().find(|def| def["name"] == "Agent").unwrap()["description"].as_str().unwrap().to_string()
    }

    #[test]
    fn rebuilds_the_captured_registries() {
        let flags = |lean, foreground| AgentPrompt { lean, fork: true, foreground, background: true, model_force: false, spawn_steer: false, web_fetch_agent: false, system_turns: true };
        assert_eq!(description(&flags(true, false)), captured(include_str!("../../assets/real_tools.json")));
        assert_eq!(description(&flags(true, true)), captured(include_str!("../../assets/tui_tools.json")));
        assert_eq!(description(&flags(false, false)), captured(include_str!("../../assets/tools_legacy12.json")));
    }

    #[test]
    fn words_each_session_shape() {
        let full = |fork, foreground, background| description(&AgentPrompt { lean: false, fork, foreground, background, model_force: false, spawn_steer: false, web_fetch_agent: false, system_turns: true });
        let interactive = full(true, true, true);
        assert!(!interactive.contains("Agents run in the background by default"));
        assert!(interactive.contains("**Don't peek.** The tool result includes an `output_file` path"));
        let no_fork = full(false, false, true);
        let lookup = if crate::embedded_search::hides_search_tools() { "`grep` via the Bash tool" } else { "the Grep tool" };
        assert!(no_fork.contains(&format!("\n## When not to use\n\nIf the target is already known, use the direct tool: Read for a known path, {lookup} for a specific symbol")), "{no_fork}");
        assert!(!no_fork.contains("## When to fork"));
        let no_background = full(true, false, false);
        assert!(no_background.contains("When the agent is done, it will return a single message back to you."));
        assert!(!no_background.contains("**Don't race**:"));
        let forced = description(&AgentPrompt { lean: false, fork: true, foreground: false, background: true, model_force: true, spawn_steer: false, web_fetch_agent: false, system_turns: true });
        assert!(!forced.contains("the `model` parameter here overrides"));
        let steered = description(&AgentPrompt { lean: true, fork: true, foreground: false, background: true, model_force: false, spawn_steer: true, web_fetch_agent: true, system_turns: true });
        assert!(steered.contains("in the conversation.\n\n**Do not spawn agents unless the user asks.**"));
        assert!(steered.contains("ordinary tool use.\n\nWhen using the Agent tool"));
    }
}
