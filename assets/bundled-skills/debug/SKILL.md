# Debug Skill

Help the user debug an issue they're encountering in this current Claude Code session.

{{JUST_ENABLED}}## Session Debug Log

The debug log for the current session is at: `{{LOG}}`

{{LOG_SECTION}}

For additional context, grep for [ERROR] and [WARN] lines across the full file.

## Daemon

No daemon lock or status file found — the background daemon does not appear to be running. If the issue involves background sessions or `claude agents`, the daemon log (if any) is at `{{DAEMON_LOG}}`.

## Issue Description

{{ISSUE}}

## Settings

Remember that settings are in:
* user - {{SETTINGS_USER}}
* project - {{SETTINGS_PROJECT}}
* local - {{SETTINGS_LOCAL}}

## Instructions

1. Review the user's issue description
2. The last 20 lines show the debug file format. Look for [ERROR] and [WARN] entries, stack traces, and failure patterns across the file
3. Consider launching the claude-code-guide subagent to understand the relevant Claude Code features
4. Explain what you found in plain language
5. Suggest concrete fixes or next steps
