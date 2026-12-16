use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::{contains_secret, format_rule, parse_rule, refused_by_policy, rule_is_valid, rules_in, source_refusal, utf16_len, Ctx, RuleValue, Source};
use crate::bash_ast::{analyze, readonly, rules};
use crate::permissions::Rule;

pub(super) fn run(ctx: &Ctx, request: &Value) -> Value {
    match compose(ctx, request) {
        Ok(answer) => answer,
        Err(refusal) => json!({"ok": false, "refusal": refusal}),
    }
}

fn compose(ctx: &Ctx, request: &Value) -> Result<Value, &'static str> {
    let request = request.as_object().ok_or("invalid_request")?;
    if !request.keys().all(|key| matches!(key.as_str(), "op" | "tool" | "input" | "destination" | "allowRuleSuppressed" | "permissionMode" | "copyOnly" | "copyPlatform")) {
        return Err("invalid_request");
    }
    let tool = request.get("tool").and_then(Value::as_str).filter(|tool| !tool.is_empty() && utf16_len(tool) <= 10_000).ok_or("invalid_request")?;
    let suppressed = request.get("allowRuleSuppressed").and_then(Value::as_bool).ok_or("invalid_request")?;
    let copy_only = match request.get("copyOnly") {
        None => false,
        Some(value) => value.as_bool().ok_or("invalid_request")?,
    };
    let platform = request.get("copyPlatform");
    if copy_only != platform.is_some()
        || platform.is_some_and(|v| !(v.is_null() || matches!(v.as_str(), Some("linux" | "macos" | "windows" | "wsl"))))
        || !matches!(request.get("permissionMode").and_then(Value::as_str), Some("acceptEdits" | "auto" | "bypassPermissions" | "default" | "dontAsk" | "plan"))
    {
        return Err("invalid_request");
    }
    let destination = match request.get("destination").and_then(Value::as_str).and_then(Source::parse) {
        Some(source @ (Source::Project | Source::Local)) => source,
        _ => return Err("invalid_request"),
    };
    let input = request.get("input").map(|input| {
        let fields = input.as_object().ok_or("invalid_request")?;
        for (key, value) in fields {
            let valid = match key.as_str() {
                "command" => value.is_string(),
                "host" => value.as_str().is_some_and(|host| utf16_len(host) <= 10_000),
                "_host" => value.is_null() || value.as_str().is_some_and(|host| utf16_len(host) <= 1000),
                _ => false,
            };
            if !valid { return Err("invalid_request"); }
        }
        Ok(fields)
    }).transpose()?;
    gate(ctx, destination, copy_only)?;
    if suppressed {
        return Err("rule_suppressed");
    }
    let kind = match tool {
        "Bash" => {
            let input = input.filter(|input| !input.contains_key("host") && input.contains_key("_host"))
                .ok_or("invalid_request")?;
            Kind::Command(input.get("command").and_then(Value::as_str).ok_or("invalid_request")?)
        }
        "WebFetch" => {
            let input = input.filter(|input| input.len() == 1).ok_or("invalid_request")?;
            Kind::Host(input.get("host").and_then(Value::as_str).ok_or("invalid_request")?)
        }
        tool if tool.starts_with("mcp__") => {
            if input.is_some() { return Err("invalid_request"); }
            Kind::Mcp(tool)
        }
        _ => return Err("unsupported_tool"),
    };
    let mode = request.get("permissionMode").and_then(Value::as_str).unwrap_or("default");
    let (rule, caution) = draft(ctx, kind, destination, mode, copy_only)?;
    let mut cautions: Vec<_> = caution.into_iter().collect();
    if destination == Source::Project {
        cautions.push("shared_with_project");
    }
    Ok(json!({"ok": true, "rule": rule, "cautions": cautions, "path": ctx.path(destination)}))
}

pub(super) enum Kind<'a> {
    Command(&'a str),
    Host(&'a str),
    Mcp(&'a str),
}

pub(super) fn gate(ctx: &Ctx, destination: Source, copy_only: bool) -> Result<(), &'static str> {
    if let Some(failure) = refused_by_policy(ctx).or_else(|| source_refusal(ctx, destination)) {
        return Err(failure.code);
    }
    if !copy_only && !crate::config::project_trusted(&ctx.cwd) {
        return Err("rule_would_not_apply");
    }
    Ok(())
}

pub(super) fn draft(ctx: &Ctx, kind: Kind, destination: Source, mode: &str, copy_only: bool) -> Result<(String, Option<&'static str>), &'static str> {
    let (rule, tool, tool_input, caution) = match kind {
        Kind::Command(command) => (command_rule(command)?, "Bash", json!({"command": command}), None),
        Kind::Host(host) => {
            let host = public_host(host)?;
            if ctx.policy.as_ref().and_then(|settings| settings.get("sandbox"))
                .and_then(|sandbox| sandbox.pointer("/network/allowManagedDomainsOnly")).and_then(Value::as_bool) == Some(true)
            {
                return Err("managed_hosts_only");
            }
            let input = json!({"url": format!("https://{host}/"), "prompt": ""});
            (format!("WebFetch(domain:{host})"), "WebFetch", input, Some("whole_domain"))
        }
        Kind::Mcp(tool) => {
            if !mcp_name(tool) { return Err("tool_name_invalid"); }
            if crate::mcp::requires_user_interaction(tool) { return Err("tool_takes_no_rule"); }
            (tool.to_string(), tool, json!({}), Some("whole_tool"))
        }
    };
    if contains_secret(&rule) || !rule_is_valid(&rule, "allow") {
        return Err("rule_would_not_apply");
    }
    if !copy_only && destination == Source::Local && crate::config::local_settings_tracked(&ctx.cwd) {
        return Err("rule_would_not_apply");
    }
    refusal_for_rules(ctx, tool, &tool_input)?;
    let mode = if mode == "plan" { "auto" } else { mode };
    let stored = parse_rule(&rule);
    if crate::permissions::allow_rule_unused_in(&stored.tool, stored.content.as_deref(), mode) {
        return Err("rule_would_not_apply");
    }
    Ok((rule, caution))
}

fn command_rule(command: &str) -> Result<String, &'static str> {
    if command.trim().is_empty() { return Err("empty"); }
    if command.len() > 300 { return Err("too_long"); }
    if command != command.trim() || !command.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
        return Err("unprintable");
    }
    if command.starts_with("certified: ") { return Err("certified_namespace"); }
    if contains_secret(command) { return Err("rule_would_not_apply"); }
    let analyze::Outcome::Simple(parsed) = analyze::analyze(command) else { return Err("not_parsed"); };
    let [part] = parsed.commands.as_slice() else { return Err("compound"); };
    if parsed.has_loop || !parsed.bare_assignment_names.is_empty() { return Err("compound"); }
    if !part.env_vars.is_empty() { return Err("env_prefix"); }
    if part.argv_source_literal != Some(true) || part.has_unquoted_glob { return Err("expansion"); }
    if part.redirects.iter().any(|r| !r.target_source_literal
        || !(r.op == ">" && r.target == "/dev/null" || r.op == ">&" && r.target.len() == 1 && r.target.as_bytes()[0].is_ascii_digit()))
    {
        return Err("redirect");
    }
    let exact = if part.redirects.is_empty() { command.to_owned() } else { rules::without_redirections(command).trim().to_owned() };
    if part.text != exact { return Err("compound"); }
    let read_only = ["basename", "cat", "cmp", "cut", "diff", "dirname", "file", "find", "grep", "head", "id", "ls", "pwd",
                     "rg", "sort", "stat", "tail", "tr", "uname", "uniq", "wc", "which", "whoami"];
    if !part.argv.first().is_some_and(|exe| read_only.contains(&exe.as_str()))
        || part.argv.iter().any(|arg| arg.starts_with("--")) || readonly::check(&exact, false) != readonly::RoVerdict::Allow
    {
        return Err("not_known_safe");
    }
    let rule = RuleValue { tool: "Bash".into(), content: Some(exact) };
    let rendered = format_rule(&rule);
    if rendered.len() > 300 { return Err("too_long"); }
    if parse_rule(&rendered) != rule || !rule.content.as_deref().is_some_and(rules::exact_rule)
        || !Rule::parse(&rendered).matches_allow("Bash", &json!({"command": command}))
    {
        return Err("not_exact_rule");
    }
    Ok(rendered)
}

fn public_host(input: &str) -> Result<String, &'static str> {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$").unwrap());
    static NUMERIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[0-9]+|0x[0-9a-f]+)$").unwrap());
    static ADDRESS_LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(
        r"^0x[0-9a-f]*$|^0[0-9]+$|^[0-9]{8,}$|^[0-9a-f-]*--[0-9a-f-]*$|^[0-9a-f]{1,4}(?:-[0-9a-f]{1,4}){7}$",
    ).unwrap());
    static EMBEDDED: LazyLock<Regex> = LazyLock::new(|| {
        let n = r"(?:[0-9]{1,3}|0[0-9]+|0x[0-9a-f]*)";
        Regex::new(&[
            format!(r"(?:^|[.-]){n}[.-]{n}[.-]{n}[.-]{n}(?:[.-]|$)"),
            format!(r"(?:^|\.){n}\.(?:{n}|[0-9]{{4,7}})(?:\.|$)"),
            format!(r"(?:^|\.){n}-{n}(?:-{n})?(?:\.|$)"),
        ].join("|")).unwrap()
    });
    let lowered = input.to_lowercase();
    let host = lowered.strip_suffix('.').unwrap_or(&lowered);
    if host.is_empty() || utf16_len(host) > 253 { return Err("host_invalid"); }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.iter().any(|label| label.starts_with("xn--")) { return Err("host_internationalized"); }
    if !labels.iter().all(|label| LABEL.is_match(label)) { return Err("host_invalid"); }
    let hex_word = |label: &str| label.len() == 8 && label.bytes().all(|b| b.is_ascii_hexdigit()) && label.bytes().any(|b| b.is_ascii_digit());
    if labels.len() < 2
        || labels.last().is_some_and(|tld| NUMERIC.is_match(tld))
        || labels.iter().any(|label| ADDRESS_LABEL.is_match(label) || hex_word(label))
        || EMBEDDED.is_match(host)
        || crate::permissions::local_hosts::not_public(host)
    {
        return Err("host_not_public");
    }
    Ok(host.to_string())
}

fn mcp_name(tool: &str) -> bool {
    if tool.len() > 300 { return false; }
    let Some((server, name)) = tool.strip_prefix("mcp__").and_then(|rest| rest.rsplit_once("__")) else { return false; };
    !server.is_empty() && !name.is_empty()
        && server.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn refusal_for_rules(ctx: &Ctx, tool: &str, input: &Value) -> Result<(), &'static str> {
    let matches = |settings: Option<&Map<String, Value>>, behavior| rules_in(settings, behavior).iter()
        .filter_map(Value::as_str).any(|rule| Rule::parse(rule).matches(tool, input));
    let layers: Vec<_> = Source::ALL.into_iter().filter(|source| ctx.enabled(*source))
        .map(|source| ctx.settings(source)).collect();
    for (behavior, managed, own) in [("deny", "managed_deny", "own_deny_rule"), ("ask", "managed_ask", "own_ask_rule")] {
        if matches(ctx.policy.as_ref(), behavior) { return Err(managed); }
        if matches(ctx.flag.as_ref(), behavior) || layers.iter().any(|settings| matches(settings.as_ref(), behavior)) {
            return Err(own);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::public_host;

    #[test]
    fn a_public_host_is_its_lowercase_name_without_the_final_dot() {
        assert_eq!(public_host("Docs.Example.COM."), Ok("docs.example.com".to_string()));
        assert_eq!(public_host("1password.com"), Ok("1password.com".to_string()));
        assert_eq!(public_host("my-app.dev"), Ok("my-app.dev".to_string()));
    }

    #[test]
    fn malformed_and_internationalized_hosts_are_refused() {
        assert_eq!(public_host(""), Err("host_invalid"));
        assert_eq!(public_host("a_b.com"), Err("host_invalid"));
        assert_eq!(public_host("-a.com"), Err("host_invalid"));
        assert_eq!(public_host("xn--bcher-kva.example"), Err("host_internationalized"));
    }

    #[test]
    fn local_private_and_address_hosts_are_not_public() {
        for host in [
            "localhost", "app.localhost", "printer.local", "db.internal", "build.corp", "box.tailnet.ts.net",
            "10.0.0.1.nip.io", "app.sslip.io", "my.lvh.me", "host.docker.internal", "orb.local", "home.arpa",
            "metadata.google.internal", "site.test", "x.onion", "1.2.3.4", "foo.123", "foo.0x1f", "7f000001.com",
            "10-0-0-1.example.com", "0x7f.example.com", "app.10.0.example.com", "localhost.example.com",
        ] {
            assert_eq!(public_host(host), Err("host_not_public"), "{host}");
        }
    }
}
