use ratatui::text::Span;
use serde_json::Value;

const SEND_TOOLS: [&str; 2] = ["slack_send_message", "slack_post_message"];

pub(super) const NAME: &str = "Slacked";

pub(super) fn is_send(full_name: &str) -> bool {
    crate::mcp::tool_use_meta(full_name).is_some_and(|(_, _, tool)| SEND_TOOLS.contains(&tool.as_str()))
}

fn channel_url(channel: &str) -> Option<String> {
    let id = channel.strip_prefix('#').unwrap_or(channel);
    let mut chars = id.chars();
    let lead = chars.next().is_some_and(|first| matches!(first, 'C' | 'D' | 'G'));
    let rest: Vec<char> = chars.collect();
    (lead && rest.len() >= 6 && rest.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
        .then(|| format!("https://slack.com/app_redirect?channel={id}"))
}

fn tag(input: &Value) -> Option<(String, Option<String>)> {
    let channel = input.get("channel_id").filter(|value| !value.is_null()).or_else(|| input.get("channel"))?.as_str()?;
    let clean: String = channel.chars().filter(|c| !matches!(*c as u32, 0x00..=0x1f | 0x7f..=0x9f)).collect();
    if clean.is_empty() {
        return None;
    }
    let label = format!("#{}", clean.strip_prefix('#').unwrap_or(&clean));
    Some((label, channel_url(channel)))
}

pub(super) fn tag_spans(input: &Value) -> Vec<Span<'static>> {
    let Some((label, url)) = tag(input) else { return Vec::new() };
    let link = url.filter(|_| crate::ansi::links_supported()).and_then(|url| crate::ansi::register_link(&url));
    let span = match link {
        Some(id) => Span::styled(label, crate::ansi::link_style(id)),
        None => Span::raw(label),
    };
    vec![Span::raw(" "), span]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_tag_names_the_channel_and_links_only_an_id() {
        assert_eq!(tag(&json!({"channel_id": "C0123ABC", "channel": "general"})), Some(("#C0123ABC".into(), Some("https://slack.com/app_redirect?channel=C0123ABC".into()))));
        assert_eq!(tag(&json!({"channel": "#general"})), Some(("#general".into(), None)));
        assert_eq!(tag(&json!({"channel": "#G9ZZZZZZ"})), Some(("#G9ZZZZZZ".into(), Some("https://slack.com/app_redirect?channel=G9ZZZZZZ".into()))));
        assert_eq!(tag(&json!({"channel": "C12345"})).and_then(|(_, url)| url), None, "an id needs six characters after its letter");
        assert_eq!(tag(&json!({"channel": "c0123abc"})).and_then(|(_, url)| url), None);
        assert_eq!(tag(&json!({"channel": "dev\u{7}ops"})).map(|(label, _)| label), Some("#devops".into()));
        assert_eq!(tag(&json!({"channel": "\u{1b}"})), None);
        assert_eq!(tag(&json!({"channel": 5})), None);
        assert_eq!(tag(&json!({"text": "hi"})), None);
    }
}
