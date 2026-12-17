use std::io::{IsTerminal, Write};

use serde_json::{json, Value};

use crate::api::ApiClient;
use crate::config;

const CRITIQUE_SYSTEM: &str = "You are an expert reviewer of auto mode classifier rules for Claude Code.

Claude Code has an \"auto mode\" that uses an AI classifier to decide whether tool calls should be auto-approved or require user confirmation. Users can write custom rules in four categories:

- **allow**: Actions the classifier should auto-approve
- **soft_deny**: Destructive/irreversible actions the classifier should block unless clear user intent authorizes them
- **hard_deny**: Security-boundary actions the classifier should block unconditionally (user intent does not clear these)
- **environment**: Context about the user's setup that helps the classifier make decisions

Your job is to critique the user's custom rules for clarity, completeness, and potential issues. The classifier is an LLM that reads these rules as part of its system prompt.

For each rule, evaluate:
1. **Clarity**: Is the rule unambiguous? Could the classifier misinterpret it?
2. **Completeness**: Are there gaps or edge cases the rule doesn't cover?
3. **Conflicts**: Do any of the rules conflict with each other?
4. **Actionability**: Is the rule specific enough for the classifier to act on?

Be concise and constructive. Only comment on rules that could be improved. If all rules look good, say so.";
const ANALYZING: &str = "Analyzing your auto mode rules\u{2026}\n\n";
const SPLICE: &str = "$defaults";
const SECTIONS: [&str; 4] = ["allow", "soft_deny", "hard_deny", "environment"];
const COLUMNS: usize = 80;

fn section(name: &str, custom: &[String], shipped: &[Value]) -> String {
    let own: Vec<&String> = custom.iter().filter(|rule| *rule != SPLICE).collect();
    if own.is_empty() {
        return String::new();
    }
    let alongside = custom.len() != own.len();
    let custom = own.iter().map(|rule| format!("- {rule}")).collect::<Vec<_>>().join("\n");
    let shipped = shipped.iter().filter_map(Value::as_str).map(|rule| format!("- {rule}")).collect::<Vec<_>>().join("\n");
    format!(
        "## {name}{}Custom:\n{custom}\n\n{}{shipped}\n\n",
        if alongside { " (custom rules added alongside the defaults)\n" } else { " (custom rules replacing defaults)\n" },
        if alongside { "Defaults also in effect:\n" } else { "Defaults being replaced:\n" },
    )
}

pub(crate) fn wrap_at(text: &str, columns: usize) -> String {
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        let mut width = 0;
        for word in line.split(' ') {
            let length = word.chars().count();
            if width > 0 && width + 1 + length > columns {
                rows.push(std::mem::take(&mut row));
                width = 0;
            } else if width > 0 || !row.is_empty() {
                row.push(' ');
                width += 1;
            }
            let mut rest: Vec<char> = word.chars().collect();
            while width + rest.len() > columns {
                let take = columns - width;
                row.extend(rest.drain(..take));
                rows.push(std::mem::take(&mut row));
                width = 0;
            }
            width += rest.len();
            row.extend(rest);
        }
        rows.push(row);
    }
    rows.iter().map(|row| row.trim_end()).collect::<Vec<_>>().join("\n")
}

fn classifier_prompt() -> String {
    const HEADING: &str = "## Output Format\n\n";
    let prompt = crate::classifier::MONITOR_PROMPT;
    let head = prompt.find(HEADING).map_or(prompt.len(), |at| at + HEADING.len());
    format!("{}{}", &prompt[..head], include_str!("../assets/critique_output_format.txt"))
}

fn out(text: &str) {
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

pub async fn run(args: &[String], custom: &[Vec<String>; 4], defaults: &Value) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_default();
    let settings = config::load_settings(&cwd, None, None, false).merged;
    let requested = crate::last_option_value(args, "--model")
        .or_else(|| crate::runtime_env::var("ANTHROPIC_MODEL").ok().filter(|model| !model.is_empty()))
        .or_else(|| settings.model.clone());
    let model = match requested {
        Some(requested) => crate::requested_model_id(&requested),
        None => crate::agent::default_model(),
    };
    let rules: String = SECTIONS
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let shipped = defaults.get(*name).and_then(Value::as_array).cloned().unwrap_or_default();
            section(name, &custom[index], &shipped)
        })
        .collect();
    let user = format!(
        "Here is the full classifier system prompt that the auto mode classifier receives:\n\n<classifier_system_prompt>\n{}\n</classifier_system_prompt>\n\nHere are the user's custom rules (each section header notes whether they replace or extend the defaults):\n\n{rules}\nPlease critique these custom rules.",
        classifier_prompt()
    );
    out(&wrap_at(ANALYZING, COLUMNS));
    let answer = match ApiClient::from_settings(&settings, Some(&model), false) {
        Ok(mut api) => {
            let inherited = crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").ok().filter(|value| !value.is_empty());
            if !std::io::stdout().is_terminal() && inherited.as_deref().is_none_or(|value| value == "cli") {
                api.set_entrypoint(true);
            }
            ask(&api, &model, &user).await
        }
        Err(error) => Err(error.to_string()),
    };
    match answer {
        Ok(text) => {
            out(&format!("{}\n", wrap_at(&text, COLUMNS)));
            0
        }
        Err(message) => {
            out("\n");
            crate::console::cli_error!("Couldn't analyze rules: {message}");
            1
        }
    }
}

async fn ask(api: &ApiClient, model: &str, user: &str) -> Result<String, String> {
    let body_model = model.strip_suffix("[1m]").unwrap_or(model);
    let account = config::global_oauth_account()
        .and_then(|record| record.get("accountUuid").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let session = api.session_id().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let header = crate::prompt::billing_header(&crate::prompt::billing_fingerprint(user), api.entrypoint());
    let body = json!({
        "model": body_model,
        "max_tokens": 4096,
        "system": [
            {"type": "text", "text": header},
            {"type": "text", "text": CRITIQUE_SYSTEM},
        ],
        "messages": [{"role": "user", "content": user}],
        "metadata": {"user_id": json!({
            "device_id": config::machine_id(),
            "account_uuid": account,
            "session_id": session,
        }).to_string()},
    });
    let betas = api.helper_betas(model).join(",");
    let reply = api.classify_once(&body, &betas, 0, "600", None).await.map_err(|error| {
        match error.status {
            Some(status) => format!("{status} {}", error.message),
            None => error.message,
        }
    })?;
    let text = reply
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| blocks.iter().find(|block| block.get("type").and_then(Value::as_str) == Some("text")))
        .and_then(|block| block.get("text").and_then(Value::as_str))
        .map(str::to_string);
    Ok(text.unwrap_or_else(|| "No feedback came back. Try again.".to_string()))
}
