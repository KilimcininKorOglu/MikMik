use crate::util::ValueExt;

use serde_json::{json, Value};

pub struct ResourceMention {
    pub server: String,
    pub uri: String,
    pub name: String,
    pub description: Option<String>,
    pub content: Value,
    unread: Option<&'static str>,
}

pub fn mentions(text: &str) -> Vec<String> {
    if !text.contains('@') {
        return Vec::new();
    }
    let masked = crate::file_mentions::without_markup(text);
    let has_colon = |name: &&str| {
        let mut inner = name.chars();
        inner.next();
        inner.next_back();
        inner.as_str().contains(':')
    };
    let quoted = crate::file_mentions::quoted_mentions(&masked).filter(|name| name.contains(char::is_whitespace));
    let mut seen = std::collections::HashSet::new();
    quoted.chain(crate::file_mentions::plain_mentions(&masked))
        .filter(has_colon)
        .filter(|name| seen.insert(*name))
        .map(str::to_owned)
        .collect()
}

pub async fn attach(rt: &crate::tools::Runtime, text: &str) -> Vec<ResourceMention> {
    attach_mentions(rt, mentions(text), false).await
}

async fn attach_mentions(rt: &crate::tools::Runtime, mentions: Vec<String>, composer: bool) -> Vec<ResourceMention> {
    let mut out = Vec::new();
    for mention in mentions {
        out.extend(read_mention(rt, &mention, composer).await);
    }
    out
}

fn unread_reason(verdict: &crate::permissions::Verdict, composer: bool) -> Option<&'static str> {
    use crate::permissions::Verdict;
    match verdict {
        Verdict::Deny(_) => Some("denied"),
        Verdict::Ask | Verdict::Classify if !composer => Some("needs_permission"),
        _ => None,
    }
}

async fn read_mention(rt: &crate::tools::Runtime, mention: &str, composer: bool) -> Option<ResourceMention> {
    let (server, uri) = mention.split_once(':')?;
    if server.is_empty() || uri.is_empty() || super::status_of(server).as_deref() != Some("connected") {
        return None;
    }
    let row = super::resources::cached_listing(server).into_iter().find(|row| row.str_at("uri") == Some(uri))?;
    let tool = super::resources::READ;
    let unread = if rt.default_tool_selection || rt.enabled_tools.iter().any(|name| name == tool) {
        let input = json!({"server": server, "uri": uri});
        let verdict = rt.policy.lock().ok()?.judge_at(&rt.cwd(), tool, &input);
        unread_reason(&verdict, composer)
    } else {
        Some("denied")
    };
    let content = if unread.is_some() {
        json!({"contents": []})
    } else {
        super::resources::read(server, uri).await.ok()?
    };
    Some(ResourceMention {
        server: server.to_string(),
        uri: uri.to_string(),
        name: row.non_empty_str("name").unwrap_or(uri).to_string(),
        description: unread.is_none().then(|| row.str_at("description").map(str::to_string)).flatten(),
        content,
        unread,
    })
}

pub fn attach_blocking(rt: &crate::tools::Runtime, text: &str) -> Vec<ResourceMention> {
    let names = mentions(text);
    let named_connected = names.iter().any(|mention| {
        mention.split_once(':').is_some_and(|(server, _)| super::status_of(server).as_deref() == Some("connected"))
    });
    if !named_connected {
        return Vec::new();
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return Vec::new();
    };
    tokio::task::block_in_place(|| handle.block_on(attach_mentions(rt, names, true)))
}

impl ResourceMention {
    pub fn record(&self) -> Value {
        let mut attachment = json!({
            "type": "mcp_resource",
            "server": self.server,
            "uri": self.uri,
            "name": self.name,
        });
        if let Some(description) = &self.description {
            attachment["description"] = json!(description);
        }
        attachment["content"] = self.content.clone();
        if let Some(reason) = self.unread {
            attachment["unread"] = json!(reason);
        }
        attachment
    }

    pub fn blocks(&self) -> Vec<String> {
        let tagged = |label: &str| vec![reminder(&format!(
            "<mcp-resource server=\"{}\" uri=\"{}\">({label})</mcp-resource>",
            attribute(&self.server),
            attribute(&self.uri),
        ))];
        match self.unread {
            Some("denied") => return tagged("Not read: this session's permissions do not allow it"),
            Some("needs_permission") => return tagged("Not read: reading it needs permission. If you need it and ReadMcpResourceTool is available, call that tool with this server and uri"),
            _ => {}
        }
        let contents = self.content.array_at("contents");
        let Some(contents) = contents.filter(|contents| !contents.is_empty()) else {
            return tagged("No content");
        };
        let mut texts = Vec::new();
        for item in contents.iter().filter(|item| item.is_object()) {
            if let Some(text) = item.str_at("text") {
                texts.push("Full contents of resource:".to_string());
                texts.push(crate::prompt::escape_reminder_close(text).into_owned());
                texts.push("Do NOT read this resource again unless you think it may have changed, since you already have the full contents.".to_string());
            } else if item.get("blob").is_some() {
                let mime = item.get("mimeType").map_or_else(
                    || "application/octet-stream".to_string(),
                    |mime| sanitize(&match mime {
                        Value::String(text) => text.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    }),
                );
                texts.push(format!("[Binary content: {mime}]"));
            }
        }
        if texts.is_empty() {
            return tagged("No displayable content");
        }
        texts.iter().map(|text| reminder(text)).collect()
    }
}

fn reminder(text: &str) -> String {
    format!("<system-reminder>\n{text}\n</system-reminder>")
}

fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}' => out.push_str(&format!("&#{};", c as u32)),
            _ => out.push(c),
        }
    }
    out
}

fn attribute(text: &str) -> String {
    sanitize(text).replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_resource_permission_precedes_empty_content() {
        use crate::permissions::{Mode, PermissionPolicy, Verdict};
        let policy = PermissionPolicy::new(Mode::Default, &[], &["ReadMcpResourceTool".into()], &[], "/work".into(), vec![], true);
        let denial = policy.judge(super::super::resources::READ, &json!({"server":"s","uri":"u"}));
        let mut item = ResourceMention {
            server: "s".into(), uri: "u".into(), name: "u".into(), description: None,
            content: json!({"contents":[]}), unread: unread_reason(&denial, true),
        };
        assert_eq!(item.record()["unread"], "denied");
        assert_eq!(item.blocks(), ["<system-reminder>\n<mcp-resource server=\"s\" uri=\"u\">(Not read: this session's permissions do not allow it)</mcp-resource>\n</system-reminder>"]);
        item.unread = unread_reason(&Verdict::Ask, false);
        assert_eq!(item.blocks(), ["<system-reminder>\n<mcp-resource server=\"s\" uri=\"u\">(Not read: reading it needs permission. If you need it and ReadMcpResourceTool is available, call that tool with this server and uri)</mcp-resource>\n</system-reminder>"]);
        item.unread = unread_reason(&Verdict::Allow("rule"), false);
        assert!(item.record().get("unread").is_none());
        assert_eq!(item.blocks(), ["<system-reminder>\n<mcp-resource server=\"s\" uri=\"u\">(No content)</mcp-resource>\n</system-reminder>"]);
    }

    #[test]
    fn mentions_follow_the_reference_tokenizer() {
        assert_eq!(mentions("read @fixture:file:///a.txt, please"), vec!["fixture:file:///a.txt"]);
        assert_eq!(mentions("x@fixture:file:///a.txt"), Vec::<String>::new());
        assert_eq!(mentions("\u{3002}@s:u"), vec!["s:u"]);
        assert_eq!(mentions("@s: @:x @s:uu @s:uu"), vec!["s:uu"]);
    }
}
