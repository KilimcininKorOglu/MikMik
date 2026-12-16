use std::time::Instant;

use chrono::{Local, TimeZone};
use serde_json::{json, Value};

use super::{note, Observer, View, ID};

const OFFER: &[(&str, &str)] = &[("1", "Learn more"), ("2", "Knew this already"), ("0", "Dismiss")];
const EXPLAINED: &[(&str, &str)] = &[("1", "Understood"), ("2", "Chat in main session"), ("0", "Dismiss")];
const ASKED: &[(&str, &str)] = &[("1", "That was helpful"), ("2", "Not relevant"), ("3", "Couldn’t understand"), ("4", "Turn off suggestions"), ("0", "Dismiss")];
const EXPLAINED_ASKED: &[(&str, &str)] = &[("1", "That was helpful"), ("2", "Didn’t understand"), ("0", "Dismiss")];

fn choices(stamp: u64, lead: Option<&str>, labels: &[(&str, &str)]) -> Value {
    let mut children = Vec::new();
    if let Some(text) = lead {
        children.push(json!({"type":"Box","props":{"marginRight":3},"children":[{"type":"Text","props":{"dimColor":true},"children":[text]}]}));
    }
    for (digit, label) in labels {
        let props = json!({"hotkey":digit,"label":label,"plain":true,"role":if *digit == "0" { Some("dismiss") } else { None },"key":format!("{stamp}:{digit}")});
        children.push(json!({"type":"Box","props":{"marginRight":3},"children":[{"type":"Button","props":props,"press":{"plugin":ID}}]}));
    }
    json!({"type":"Box","props":{"flexWrap":"wrap"},"children":children})
}

fn heading(tag: &str, line: &str) -> Value {
    json!({"type":"Text","children":[{"type":"Text","props":{"dimColor":true},"children":[tag," · "]},line]})
}

fn debug_line(check: &Value) -> Value {
    let clock = check["at"].as_i64().and_then(|at| Local.timestamp_millis_opt(at).single()).map(|t| t.format("%H:%M:%S").to_string()).unwrap_or_default();
    let text = format!("debug · check {} · step {} · {} · {:.1}s · {clock}", check["number"], check["step"], check["outcome"].as_str().unwrap_or_default(), check["latencyMs"].as_f64().unwrap_or_default() / 1000.0);
    json!({"type":"Text","props":{"dimColor":true,"wrap":"truncate-end"},"children":[text]})
}

impl Observer {
    pub(crate) fn tree(&self, survey: bool, working: bool, visible: bool) -> Option<Value> {
        let view = self.session.view.as_ref();
        let debug = self.debug && !self.session.checks.is_empty();
        if visible && !working && !survey && !debug && matches!(view, Some(View::Offer { .. })) {
            if self.idle.get().is_none() { self.idle.set(Some(Instant::now())); }
        } else {
            self.idle.set(None);
        }
        if survey && !matches!(view, Some(View::Explained { .. })) { return None }
        let mut nodes = Vec::new();
        if debug && !survey { nodes.extend(self.session.checks.iter().map(debug_line)); }
        match view {
            Some(View::Offer { line, .. }) => {
                nodes.push(heading(self.session.tag(), line));
                nodes.push(choices(self.generation, None, OFFER));
            }
            Some(View::Explaining { .. }) => nodes.push(json!({"type":"Text","props":{"dimColor":true},"children":["One moment…"]})),
            Some(View::Explained { line, text, .. }) => {
                nodes.push(heading(self.session.tag(), line));
                for card in note::cards(text) {
                    let mut parts = Vec::new();
                    if !card.title.is_empty() { parts.push(json!({"type":"Text","props":{"bold":true},"children":[card.title]})); }
                    if !card.lead.is_empty() { parts.push(json!({"type":"Text","children":[card.lead]})); }
                    if !card.sketch.is_empty() { parts.push(json!({"type":"Code","props":{"language":"text","wrap":"truncate-end","source":card.sketch.join("\n")}})); }
                    if !card.caption.is_empty() { parts.push(json!({"type":"Text","children":[card.caption]})); }
                    nodes.push(json!({"type":"Box","props":{"flexDirection":"column","marginTop":1},"children":parts}));
                }
                if !survey { nodes.push(choices(self.generation, None, EXPLAINED)); }
            }
            Some(View::Asked { iteration, .. }) => nodes.push(choices(self.generation, Some("Dismissed."), if iteration.is_some() { EXPLAINED_ASKED } else { ASKED })),
            Some(View::Failed { .. }) => nodes.push(choices(self.generation, Some("Couldn’t write that explanation ·"), &[("0", "OK")])),
            Some(View::Off { .. }) | None => {}
        }
        (!nodes.is_empty()).then(|| json!({"type":"Box","props":{"marginLeft":2,"marginTop":1,"flexDirection":"column"},"children":nodes}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_unexplained_dismissal_can_offer_to_disable_notes() {
        let row = choices(14, Some("Dismissed."), ASKED);
        assert_eq!(row["children"][4]["children"][0]["props"]["key"], "14:4");
        assert_eq!(row["children"][5]["children"][0]["props"]["role"], "dismiss");
        let row = choices(15, Some("Dismissed."), EXPLAINED_ASKED);
        assert_eq!(row["children"][3]["children"][0]["props"]["hotkey"], "0");
    }
}
