use std::sync::OnceLock;

use crate::tui::panel::ChannelRef;

struct Launch {
    channels: Vec<ChannelRef>,
    dev: Vec<ChannelRef>,
}

static LAUNCH: OnceLock<Launch> = OnceLock::new();

pub fn parse(values: &[String], flag: &str) -> Result<Vec<ChannelRef>, String> {
    let mut entries = Vec::new();
    let mut untagged = Vec::new();
    for value in values {
        if let Some(rest) = value.strip_prefix("plugin:") {
            match rest.find('@') {
                Some(at) if at > 0 && at < rest.len() - 1 => entries.push(ChannelRef::Plugin {
                    name: rest[..at].to_string(),
                    marketplace: rest[at + 1..].to_string(),
                }),
                _ => untagged.push(value.as_str()),
            }
        } else if let Some(name) = value.strip_prefix("server:").filter(|name| !name.is_empty()) {
            entries.push(ChannelRef::Server { name: name.to_string() });
        } else {
            untagged.push(value.as_str());
        }
    }
    if untagged.is_empty() {
        return Ok(entries);
    }
    Err(format!(
        "{flag} entries must be tagged: {}\n  plugin:<name>@<marketplace>  \u{2014} plugin-provided channel (allowlist enforced)\n  server:<name>                \u{2014} manually configured MCP server",
        untagged.join(", ")
    ))
}

pub fn parse_launch(channels: &[String], dev: &[String], interactive: bool) -> Result<(), String> {
    let channels = if channels.is_empty() { Vec::new() } else { parse(channels, "--channels")? };
    let dev = if interactive && !dev.is_empty() {
        parse(dev, "--dangerously-load-development-channels")?
    } else {
        Vec::new()
    };
    let _ = LAUNCH.set(Launch { channels, dev });
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupNotice {
    pub headline: String,
    pub reason: &'static str,
}

pub fn startup_notice() -> Option<StartupNotice> {
    let launch = LAUNCH.get()?;
    notice_for(&launch.channels, &launch.dev, crate::tips::provider() != "firstParty")
}

fn notice_for(channels: &[ChannelRef], dev: &[ChannelRef], third_party: bool) -> Option<StartupNotice> {
    if channels.is_empty() && dev.is_empty() {
        return None;
    }
    let label = match (dev.is_empty(), channels.is_empty()) {
        (false, false) => "Channels",
        (false, true) => "--dangerously-load-development-channels",
        (true, _) => "--channels",
    };
    let list = channels.iter().chain(dev).map(ChannelRef::label).collect::<Vec<_>>().join(", ");
    Some(StartupNotice {
        headline: format!("{label} ignored ({list})"),
        reason: if third_party {
            "Channels are not available on third-party providers"
        } else {
            "Channels are not currently available"
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn untagged_channel_values_refuse_the_launch() {
        assert_eq!(
            parse(&values(&["plugin:fake@market@x", "server:bridge"]), "--channels"),
            Ok(vec![
                ChannelRef::Plugin { name: "fake".into(), marketplace: "market@x".into() },
                ChannelRef::Server { name: "bridge".into() },
            ])
        );
        assert_eq!(
            parse(&values(&["bridge", "server:", "plugin:@m", "plugin:a@", "server:ok"]), "--channels").unwrap_err(),
            "--channels entries must be tagged: bridge, server:, plugin:@m, plugin:a@\n  plugin:<name>@<marketplace>  \u{2014} plugin-provided channel (allowlist enforced)\n  server:<name>                \u{2014} manually configured MCP server"
        );
    }

    #[test]
    fn the_startup_notice_names_the_ignored_channels() {
        let server = |name: &str| ChannelRef::Server { name: name.into() };
        let plugin = ChannelRef::Plugin { name: "fake".into(), marketplace: "m".into() };
        assert_eq!(notice_for(&[], &[], false), None);
        assert_eq!(
            notice_for(&[plugin.clone()], &[], false),
            Some(StartupNotice {
                headline: "--channels ignored (plugin:fake@m)".into(),
                reason: "Channels are not currently available",
            })
        );
        assert_eq!(
            notice_for(&[], &[server("dev")], false).unwrap().headline,
            "--dangerously-load-development-channels ignored (server:dev)"
        );
        assert_eq!(
            notice_for(&[plugin], &[server("dev")], true),
            Some(StartupNotice {
                headline: "Channels ignored (plugin:fake@m, server:dev)".into(),
                reason: "Channels are not available on third-party providers",
            })
        );
    }
}
