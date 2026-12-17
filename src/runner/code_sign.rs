use std::io::Write;

const MAX_BODY_SHOWN: usize = 200;

struct Request {
    buffer_file: String,
}

fn parse(args: &[String]) -> Result<Request, String> {
    let mut sign = false;
    let mut file: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "-Y" && args.get(index + 1).map(String::as_str) == Some("sign") {
            sign = true;
            index += 1;
        } else if arg == "-n" || arg == "-f" {
            index += 1;
        } else if arg.starts_with('-') {
            if args.get(index + 1).is_some_and(|next| !next.starts_with('-')) {
                index += 1;
            }
        } else if file.is_none() {
            file = Some(arg.to_string());
        }
        index += 1;
    }
    if !sign {
        return Err(format!("code-sign: only SSH-style signing (-Y sign) is supported; got: {}", args.join(" ")));
    }
    match file {
        Some(buffer_file) if !buffer_file.is_empty() => Ok(Request { buffer_file }),
        _ => Err("code-sign: no file specified to sign".into()),
    }
}

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().filter(|v| !v.is_empty())
}

fn object_format() -> &'static str {
    let output = crate::platform::command("git").args(["rev-parse", "--show-object-format"]).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output();
    match output {
        Ok(out) if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "sha256" => "sha256",
        _ => "sha1",
    }
}

async fn sign(request: &Request) -> Result<(), String> {
    let session = env("CLAUDE_CODE_REMOTE_SESSION_ID").or_else(|| env("CLAUDE_RUNNER_SESSION_ID").map(|id| id.strip_prefix("session_").map(|rest| format!("cse_{rest}")).unwrap_or(id)));
    let valid = session.as_deref().is_some_and(|id| id.strip_prefix("cse_").is_some_and(|rest| (1..=124).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')));
    let Some(session) = session.filter(|_| valid) else {
        return Err("code-sign: CLAUDE_CODE_REMOTE_SESSION_ID (child) / CLAUDE_RUNNER_SESSION_ID (lifecycle hook) is unset or malformed \u{2014} is this process a descendant of a runner-spawned session or hook?".into());
    };
    let Some(token) = env("CLAUDE_CODE_SESSION_ACCESS_TOKEN") else { return Err("code-sign: CLAUDE_CODE_SESSION_ACCESS_TOKEN is unset".into()) };
    let base = env("SESSION_INGRESS_URL").or_else(|| env("ANTHROPIC_BASE_URL")).or_else(|| env("CLAUDE_RUNNER_API_BASE_URL")).unwrap_or_default();
    let base = base.trim_end_matches('/').to_string();
    if base.is_empty() {
        return Err("code-sign: ANTHROPIC_BASE_URL (child) / CLAUDE_RUNNER_API_BASE_URL (lifecycle hook) is unset".into());
    }
    let contents = std::fs::read_to_string(&request.buffer_file).map_err(|error| error.to_string())?;
    let body = serde_json::json!({"contents": contents, "source": {"type": "git_repository"}, "git_object_format": object_format()});
    let url = format!("{base}/v1/code/sessions/{session}/sign-commit");
    let response = crate::bridge::api::client()
        .post(&url)
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("x-environment-runner-version", format!("shr-{}", crate::config::VERSION))
        .header("authorization", format!("Bearer {token}"))
        .timeout(std::time::Duration::from_secs(30))
        .body(body.to_string())
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        let shown = if text.chars().count() > MAX_BODY_SHOWN { format!("{}\u{2026}", text.chars().take(MAX_BODY_SHOWN).collect::<String>()) } else { text };
        return Err(format!("code-sign: sign-commit returned HTTP {}{}", status.as_u16(), if shown.is_empty() { String::new() } else { format!(": {shown}") }));
    }
    let data: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    let Some(signature) = data.get("signature").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) else {
        return Err("code-sign: response missing signature".into());
    };
    let mut file = std::fs::File::create(format!("{}.sig", request.buffer_file)).map_err(|error| error.to_string())?;
    file.write_all(signature.as_bytes()).map_err(|error| error.to_string())?;
    Ok(())
}

pub async fn run(args: &[String]) -> i32 {
    let result = match parse(args) {
        Ok(request) => sign(&request).await,
        Err(message) => Err(message),
    };
    match result {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}
