use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

type Sent = HashMap<String, HashSet<String>>;

static SENT: Mutex<Option<Sent>> = Mutex::new(None);

static MEMO: Mutex<Option<HashSet<String>>> = Mutex::new(None);

static PENDING: Mutex<Option<(Value, String)>> = Mutex::new(None);

const LEAD: &str = "The following skills are available for use with the Skill tool:";
const SCRIPT_LEAD: &str = "The following skills are available; a script loads one with `await tools.Skill({skill: \"name\"})`, and its instructions arrive as a message right after the script's result:";

pub(crate) fn listing(content: &str) -> String {
    render(content, crate::code_mode::enabled(), false, false)
}

fn render(content: &str, script: bool, adds: bool, shortened: bool) -> String {
    let lead = if script { SCRIPT_LEAD } else { LEAD };
    let mut text = if adds {
        let lead = lead.trim_end_matches(':').replacen("are available", "are also available", 1);
        format!("{lead}. This list adds to the skills listed earlier in this conversation and is not the full list:\n\n{}", content.trim_end())
    } else {
        format!("{lead}\n\n{}", content.trim_end())
    };
    if shortened {
        text.push_str("\n\nThis list is shortened to save room: a description that ends in … is cut there. The skills themselves are not cut. When a request fits a skill's name or the shown part of its description, use the skill.");
    }
    text
}

pub(crate) fn addition(attachment: &mut Value, content: &str) -> String {
    let adds = crate::config::growthbook_feature("tengu_hazy_boole") == Some(Value::Bool(true));
    attachment["isInitial"] = json!(false);
    if adds {
        attachment["addsToEarlier"] = json!(true);
    }
    render(content, crate::code_mode::enabled(), adds, attachment["shortened"] == true)
}

#[test]
fn catalog_skill_listing() {
    assert_eq!(render("- a", false, false, false), "The following skills are available for use with the Skill tool:\n\n- a");
    assert_eq!(render("- a: b…", false, true, true), "The following skills are also available for use with the Skill tool. This list adds to the skills listed earlier in this conversation and is not the full list:\n\n- a: b…\n\nThis list is shortened to save room: a description that ends in … is cut there. The skills themselves are not cut. When a request fits a skill's name or the shown part of its description, use the skill.");
}

pub(crate) fn has_listing(text: &str) -> bool {
    text.lines().any(|line| matches!(line, LEAD | SCRIPT_LEAD))
}

pub fn note_initial(names: &[String], digests: &[String]) {
    crate::skills::debug_log_line(&format!("Sending {} skills via attachment (initial)", names.len()));
    let mut sent = Sent::with_capacity(names.len());
    remember(&mut sent, names, digests);
    *SENT.lock().unwrap_or_else(|error| error.into_inner()) = Some(sent);
    let mut memo = MEMO.lock().unwrap_or_else(|error| error.into_inner());
    memo.get_or_insert_with(HashSet::new).extend(names.iter().cloned());
}

fn remember(sent: &mut Sent, names: &[String], digests: &[String]) {
    for (name, digest) in names.iter().zip(digests) {
        sent.entry(name.clone()).or_default().insert(digest.clone());
    }
}

fn fresh_digest(sent: &Sent, memo: Option<&HashSet<String>>, mcp: &HashSet<String>, entry: &crate::skills::ListingEntry) -> Option<String> {
    if !mcp.contains(&entry.name) && !memo.is_some_and(|names| names.contains(&entry.name)) {
        return None;
    }
    let digest = entry.digest();
    if sent.get(&entry.name).is_some_and(|known| known.contains(&digest)) { None } else { Some(digest) }
}

fn reading(cwd: &Path) -> Vec<crate::skills::ListingEntry> {
    let skills = crate::skills::discover(cwd);
    let commands = crate::commands::dispatchable_commands(cwd);
    crate::skills::entries(&skills, &commands)
}

pub fn reload(cwd: &Path) -> (usize, usize) {
    let now: HashSet<String> = reading(cwd).into_iter().map(|entry| entry.name).collect();
    let mut memo = MEMO.lock().unwrap_or_else(|error| error.into_inner());
    let (added, removed) = match memo.as_ref() {
        Some(before) => (now.difference(before).count(), before.difference(&now).count()),
        None => (0, 0),
    };
    *memo = Some(now);
    (added, removed)
}

pub fn dynamic(cwd: &Path, model: &str, skill_tool: bool) -> Option<String> {
    if !skill_tool {
        return None;
    }
    let mut guard = SENT.lock().unwrap_or_else(|error| error.into_inner());
    let sent = guard.as_mut()?;
    // MCP skills can arrive mid-conversation; disk skills wait for a reload.
    let mcp: HashSet<String> = crate::mcp::skills::commands().into_iter().map(|skill| skill.name).collect();
    let entries = reading(cwd);
    let memo = MEMO.lock().unwrap_or_else(|error| error.into_inner());
    let mut fresh = Vec::new();
    let mut digests = Vec::new();
    for entry in entries {
        if let Some(digest) = fresh_digest(sent, memo.as_ref(), &mcp, &entry) {
            fresh.push(entry);
            digests.push(digest);
        }
    }
    drop(memo);
    if fresh.is_empty() {
        return None;
    }
    crate::skills::debug_log_line(&format!("Sending {} skills via attachment (dynamic)", fresh.len()));
    let names: Vec<String> = fresh.iter().map(|entry| entry.name.clone()).collect();
    remember(sent, &names, &digests);
    let content = crate::skills::listing_content(&fresh, model, cwd);
    let content = content.trim_end();
    let mut attachment = crate::transcript::attach_skill_listing(content, names, digests);
    let text = addition(&mut attachment, content);
    *PENDING.lock().unwrap_or_else(|error| error.into_inner()) = Some((attachment, text.clone()));
    Some(text)
}

pub fn take_pending() -> Option<(Value, String)> {
    PENDING.lock().unwrap_or_else(|error| error.into_inner()).take()
}

#[cfg(test)]
mod tests {
    use super::{fresh_digest, remember, HashSet, Sent};

    #[test]
    fn resumed_listings_recognize_both_invocation_modes() {
        for lead in [super::LEAD, super::SCRIPT_LEAD] {
            assert!(super::has_listing(&format!("# Environment\n\n{lead}\n\n- check: verify")));
            assert!(!super::has_listing(&format!("- check: {lead}")));
        }
    }

    #[test]
    fn disk_skills_wait_for_reload_but_live_mcp_skills_do_not() {
        let entry = crate::skills::ListingEntry {
            name: "probe-skill".into(), description: "first".into(), front_name: None,
            name_only: false, display: "probe-skill".into(), fixed: false,
        };
        let empty = HashSet::new();
        let known = HashSet::from([entry.name.clone()]);
        let sent = Sent::new();
        assert!(fresh_digest(&sent, Some(&empty), &empty, &entry).is_none());
        assert_eq!(fresh_digest(&sent, Some(&known), &empty, &entry), Some(entry.digest()));
        assert_eq!(fresh_digest(&sent, Some(&empty), &known, &entry), Some(entry.digest()));
    }

    #[test]
    fn reverting_to_an_earlier_digest_does_not_announce_it_twice() {
        let mut entry = crate::skills::ListingEntry {
            name: "alpha".into(), description: "first".into(), front_name: Some("common".into()),
            name_only: false, display: "alpha".into(), fixed: false,
        };
        let mut sent = Sent::new();
        let mcp = HashSet::from(["alpha".to_owned(), "other".to_owned()]);
        let names = std::slice::from_ref(&entry.name);
        remember(&mut sent, names, &[entry.digest()]);
        entry.description = "second".into();
        let changed = fresh_digest(&sent, None, &mcp, &entry).unwrap();
        remember(&mut sent, names, &[changed]);
        entry.description = "first".into();
        assert!(fresh_digest(&sent, None, &mcp, &entry).is_none());
        entry.name = "other".into();
        assert!(fresh_digest(&sent, None, &mcp, &entry).is_some());
    }
}
