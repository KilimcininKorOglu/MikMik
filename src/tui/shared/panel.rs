//! The channels of the command line and the price of a session.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelRef {
    Plugin { name: String, marketplace: String },
    Server { name: String },
}

impl ChannelRef {
    pub fn label(&self) -> String {
        match self {
            ChannelRef::Plugin { name, marketplace } => format!("plugin:{name}@{marketplace}"),
            ChannelRef::Server { name } => format!("server:{name}"),
        }
    }
}

pub fn channel_refs(args: &[String]) -> Vec<ChannelRef> {
    let mut out = Vec::new();
    let mut take = false;
    for arg in args {
        if arg == "--channels" || arg == "--dangerously-load-development-channels" {
            take = true;
            continue;
        }
        if take {
            if arg.starts_with("--") {
                take = false;
                continue;
            }
            out.extend(parse_channel(arg));
        }
    }
    out
}

fn parse_channel(value: &str) -> Option<ChannelRef> {
    if let Some(rest) = value.strip_prefix("server:") {
        return (!rest.is_empty()).then(|| ChannelRef::Server { name: rest.to_string() });
    }
    let rest = value.strip_prefix("plugin:")?;
    let (name, marketplace) = rest.split_once('@')?;
    (!name.is_empty() && !marketplace.is_empty()).then(|| ChannelRef::Plugin {
        name: name.to_string(),
        marketplace: marketplace.to_string(),
    })
}

// `--channels`'s values come one per flag or after it; `channel_refs` reads
// the process arguments once.
pub fn process_channel_refs() -> Vec<ChannelRef> {
    let args: Vec<String> = crate::argv::args().collect();
    channel_refs(&args)
}

pub const UNKNOWN_MODEL_COST_NOTE: &str = "costs may be inaccurate due to usage of unknown models";
pub const ORG_MODEL_PRICING_NOTE: &str = "at your organization's configured rates";

pub fn dollars(usd: f64) -> String {
    if usd > 0.5 {
        format!("${:.2}", (usd * 100.0).round() / 100.0)
    } else {
        format!("${usd:.4}")
    }
}

pub fn unknown_price(org: Option<&crate::model_switch::OrgPricing>, model: &str) -> bool {
    org.is_none_or(|org| org.row(model).is_none()) && crate::model::info(model).is_none()
}

pub fn estimated_cost<'a>(usd: f64, billed: impl IntoIterator<Item = &'a str>) -> String {
    let org = crate::model_switch::OrgPricing::load();
    let unknown = billed.into_iter().any(|model| unknown_price(org.as_ref(), model));
    cost_with_notes(usd, unknown, org.is_some())
}

pub fn cost_with_notes(usd: f64, unknown: bool, org_priced: bool) -> String {
    let notes: Vec<&str> = [unknown.then_some(UNKNOWN_MODEL_COST_NOTE), org_priced.then_some(ORG_MODEL_PRICING_NOTE)]
        .into_iter()
        .flatten()
        .collect();
    if notes.is_empty() {
        dollars(usd)
    } else {
        format!("{} ({})", dollars(usd), notes.join("; "))
    }
}
