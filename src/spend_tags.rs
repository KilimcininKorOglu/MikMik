use std::sync::{Mutex, atomic::{AtomicBool, Ordering}};
use std::time::Duration;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::{Value, json};
use crate::usage_limits as account;

pub(crate) const BETA: &str = "request-tags-2026-08-21";
pub(crate) const FAILED: &str = "Couldn't load your organization's tags, so nothing changed. Try /tags again.";
const OFF: &str = "Session tags aren't on for your account. If you expected them, ask your admin.";
const EMPTY: &str = "Your organization hasn't allowed any tags on sessions yet. If you expected some, ask your admin.";
const BLOCKED: &str = "This session can't send tags because experimental API features are off or the API refused tags, so nothing changed.";
static REFUSED: AtomicBool = AtomicBool::new(false);
static STARTED_WITH_TAGS: Mutex<Option<String>> = Mutex::new(None);
const POLICY: &str = "allow_projects_tool";
const RESTART: &str = "/tags is available for your organization but wasn't when this session started. Restart Claude Code to use it.";
static ACTIVE: Mutex<Option<(String, Selection)>> = Mutex::new(None);

type Answer<T> = Result<T, &'static str>;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Key {
    pub key_id: uuid::Uuid,
    pub name: String,
    #[serde(default)]
    pub required_on_chats_and_sessions: bool,
}
#[derive(Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Pick {
    pub key_id: uuid::Uuid,
    pub value_id: uuid::Uuid,
    #[serde(default)]
    pub key_name: String,
    #[serde(default)]
    pub value: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Choice {
    pub value_id: uuid::Uuid,
    pub value: String,
}
struct Selection {
    organization_uuid: String,
    picks: Vec<Pick>,
}

fn organization() -> Option<String> {
    if !crate::config::growthbook_feature("tengu_gentle_cupcake").as_ref().is_some_and(crate::flags::truthy)
        || account::essential_traffic() || !account::first_party() || account::hosted() || !crate::cloud::first_party_base_url()
        || !account::subscriber() || !account::profile_scope() { return None; }
    account::organization_uuid()
}

pub(crate) fn listed() -> bool {
    let started = STARTED_WITH_TAGS.lock().unwrap_or_else(|e| e.into_inner());
    started.is_some() && started.as_ref() == account::organization_uuid().as_ref()
}

pub(crate) fn unavailable_reason() -> Option<String> {
    let org = organization()?;
    if let Some(reason) = crate::policy_limits::denied(POLICY) {
        return Some(reason);
    }
    let config = crate::config::global_root_shared();
    (config["spendTagsServedCache"][&org]["served"] == true).then(|| RESTART.to_owned())
}

async fn rpc(org: &str, method: &str, body: Value) -> Answer<Value> {
    if organization().as_deref() != Some(org) || !crate::policy_limits::allowed(POLICY) { return Err(OFF); }
    let path = format!("/claudeai-rpc/anthropic.claudeai_content.v1.ProjectTagsService/{method}");
    let reply = account::call(reqwest::Method::POST, &path, Some(&body), &[("connect-protocol-version", "1".into())], Duration::from_secs(10)).await.map_err(|_| FAILED)?;
    if !reply.ok() || organization().as_deref() != Some(org) { return Err(FAILED); }
    reply.body.ok_or(FAILED)
}

fn allowed(body: &Value) -> Answer<Vec<Key>> {
    if body["sessionTagsReported"] != true { return Err(OFF); }
    let keys = body.get("keys").ok_or(EMPTY)?;
    let keys: Vec<Key> = Deserialize::deserialize(keys).map_err(|_| FAILED)?;
    if keys.is_empty() { return Err(EMPTY); }
    Ok(keys)
}

fn list_request(org: &str) -> Value {
    json!({"organizationUuid": org})
}

async fn keys(org: &str) -> Answer<Vec<Key>> {
    let body = rpc(org, "ListSpendTagKeys", list_request(org)).await?;
    allowed(&body)
}

fn discovery(body: &Value, now: i64) -> Value {
    let mut entry = json!({"served":body["sessionTagsReported"] == true,"timestamp":now});
    if let Ok(keys) = allowed(body) {
        entry["requiredKeys"] = Value::Array(keys.iter().filter(|key| key.required_on_chats_and_sessions)
            .map(|key| json!({"keyId":key.key_id,"name":key.name})).collect());
    }
    entry
}

fn stored_ids(text: &str) -> Option<Vec<Value>> {
    let mut tags = Vec::new();
    for pair in text.split(',') {
        let (key, value) = pair.split_once(':')?;
        if tags.len() == 5 || tags.iter().any(|tag: &Value| tag["keyId"] == key) { return None; }
        let key = uuid::Uuid::parse_str(key).ok()?;
        let value = uuid::Uuid::parse_str(value).ok()?;
        tags.push(json!({"keyId":key,"valueId":value}));
    }
    Some(tags)
}

pub(crate) fn start(session: &str, resumed: bool) {
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *STARTED_WITH_TAGS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let Some(org) = organization() else { return };
    if !crate::policy_limits::allowed(POLICY) { return; }
    let root = crate::config::global_root_shared();
    let cache = &root["spendTagsServedCache"][&org];
    let served = cache["served"] == true;
    *STARTED_WITH_TAGS.lock().unwrap_or_else(|e| e.into_inner()) = served.then(|| org.clone());
    let age = chrono::Utc::now().timestamp_millis().saturating_sub(cache["timestamp"].as_i64().unwrap_or_default());
    if age >= 3_600_000 {
        let org = org.clone();
        tokio::spawn(async move {
            let Ok(body) = rpc(&org, "ListSpendTagKeys", list_request(&org)).await else { return };
            let entry = discovery(&body, chrono::Utc::now().timestamp_millis());
            if let Err(error) = crate::config::transact_global(|root| {
                root["spendTagsServedCache"][&org] = entry;
                Ok(())
            }) {
                crate::skills::debug_log_line(&format!("[spend-tags] could not save: {error}"));
            }
        });
    }
    if !served || !resumed { return; }
    let Some(tags) = root["spendTagsByConversation"][&org][session].as_str().and_then(stored_ids) else { return };
    let session = session.to_owned();
    tokio::spawn(async move {
        let request = json!({"organizationUuid":org,"tags":tags});
        let Ok(body) = rpc(&org, "GetSpendTagNames", request).await else { return };
        let Ok(picks) = Vec::<Pick>::deserialize(&body["tags"]) else { return };
        if !picks.is_empty() && picks.len() <= tags.len() && picks.iter().all(|pick| {
            tags.contains(&json!({"keyId":pick.key_id,"valueId":pick.value_id}))
        }) {
            ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert((session, Selection { organization_uuid: org, picks }));
        }
    });
}

#[cfg_attr(test, derive(Default))]
pub(crate) struct Menu {
    org: String,
    pub keys: Vec<Key>,
    pub picks: Vec<Pick>,
}

impl Menu {
    fn current(session: &str, org: &str) -> Vec<Pick> {
        ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            .filter(|(s, v)| s == session && v.organization_uuid == org)
            .map(|(_, v)| v.picks.clone()).unwrap_or_default()
    }

    pub fn required(session: &str) -> Option<Self> {
        let org = organization()?;
        let root = crate::config::global_root_shared();
        let required = root["spendTagsServedCache"][&org]["requiredKeys"].as_array()?;
        if required.is_empty() || !crate::policy_limits::allowed(POLICY) || crate::api::experimental_betas_off()
            || REFUSED.load(Ordering::Relaxed) || crate::api::attribution_project::resolve().is_some_and(|r| r.project.is_some()) {
            return None;
        }
        let picks = Self::current(session, &org);
        let mut key = required.iter().filter_map(|row| Key::deserialize(row).ok())
            .find(|key| !picks.iter().any(|pick| pick.key_id == key.key_id))?;
        key.required_on_chats_and_sessions = true;
        Some(Self { org, keys: vec![key], picks })
    }

    pub async fn clear(session: &str) -> Answer<String> {
        let org = organization().ok_or(OFF)?;
        let mut picks = Self::current(session, &org);
        if picks.is_empty() { return Err("This session doesn't have any tags."); }
        let root = crate::config::global_root_shared();
        if let Some(required) = root["spendTagsServedCache"][&org]["requiredKeys"].as_array() {
            picks.retain(|p| required.iter().any(|k| k["keyId"] == p.key_id.to_string()));
        } else {
            let keys = keys(&org).await?;
            picks.retain(|p| keys.iter().any(|k| k.key_id == p.key_id && k.required_on_chats_and_sessions));
        }
        let kept = picks.iter().map(|p| p.key_name.as_str()).collect::<Vec<_>>().join(", ");
        let result = Self { org, keys: Vec::new(), picks }.save(session)?;
        Ok(if kept.is_empty() { result } else { format!("Tags are cleared, except what your organization requires ({kept}). This applies from your next message.") })
    }
    pub async fn open(session: &str) -> Answer<Self> {
        let org = organization().ok_or("Tags need a direct connection to Anthropic with nonessential traffic on, so nothing changed.")?;
        if crate::api::attribution_project::resolve().is_some_and(|r| r.project.is_some()) { return Err("This session has a Project, so tags picked here wouldn't be sent. Nothing changed."); }
        if crate::api::experimental_betas_off() || REFUSED.load(Ordering::Relaxed) { return Err(BLOCKED); }
        let keys = keys(&org).await?;
        let picks = Self::current(session, &org);
        Ok(Self { org, keys, picks })
    }

    pub async fn search(&self, key: usize, prefix: &str) -> Answer<Vec<Choice>> {
        let body = rpc(&self.org, "SearchSpendTagValues", json!({"organizationUuid":self.org, "keyId": self.keys[key].key_id, "prefix":prefix, "pageSize":50})).await?;
        body.get("values").map(|values| Vec::deserialize(values).map_err(|_| FAILED)).unwrap_or(Ok(Vec::new()))
    }

    pub fn choose(&mut self, index: usize, choice: &Choice) -> Answer<()> {
        let key = &self.keys[index];
        let pick = Pick { key_id:key.key_id, key_name:key.name.clone(), value_id:choice.value_id, value:choice.value.clone() };
        if let Some(old) = self.picks.iter_mut().find(|p| p.key_id == key.key_id) { *old = pick; }
        else if self.picks.len() == 5 { return Err("A session can have 5 tags at most, so nothing changed. To add a different one, run /tags and clear a tag first."); }
        else { self.picks.push(pick); }
        Ok(())
    }

    pub fn save(self, session: &str) -> Answer<String> {
        if organization().as_deref() != Some(&self.org) { return Err(OFF); }
        let selection = Selection { organization_uuid: self.org, picks:self.picks };
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        let old = active.as_ref().filter(|(s,v)| s == session && v.organization_uuid == selection.organization_uuid);
        let previous = old.map_or(&[][..], |(_,v)| v.picks.as_slice());
        if previous == selection.picks { return Ok("Tags unchanged.".into()); }
        let message = change_message(previous, &selection.picks);
        crate::config::transact_global(|root| {
            persist(root, session, &selection);
            Ok(())
        }).map_err(|_| FAILED)?;
        *active = Some((session.to_string(), selection));
        Ok(message)
    }
}

fn change_message(old: &[Pick], picks: &[Pick]) -> String {
    if picks.is_empty() { return "Tags are cleared, from your next message.".into(); }
    let changed = picks.iter().filter(|pick| !old.contains(pick))
        .map(|pick| format!("{} is now {}", pick.key_name, pick.value)).collect::<Vec<_>>();
    format!("{}, from your next message.", changed.join(", "))
}

fn persist(root: &mut Value, session: &str, selection: &Selection) {
    let org = &selection.organization_uuid;
    let conversations = &mut root["spendTagsByConversation"][org];
    if selection.picks.is_empty() {
        if let Some(map) = conversations.as_object_mut() { map.remove(session); }
        return;
    }
    let mut ids: Vec<_> = selection.picks.iter().map(|p| format!("{}:{}", p.key_id, p.value_id)).collect();
    ids.sort_unstable();
    conversations[session] = Value::String(ids.join(","));
    for pick in &selection.picks {
        let recent = &mut root["spendTagsLastUsed"][org][pick.key_id.to_string()];
        let value = json!(pick.value_id);
        if let Some(values) = recent.as_array_mut() {
            values.retain(|v| *v != value);
            values.insert(0, value);
        } else {
            *recent = Value::Array(vec![value]);
        }
    }
}

fn encoded(picks: &[Pick]) -> Value {
    Value::Object(picks.iter().map(|p| (format!("claude_spend_tag:{}", URL_SAFE_NO_PAD.encode(p.key_id.as_bytes())), Value::String(URL_SAFE_NO_PAD.encode(p.value_id.as_bytes())))).collect())
}

pub(crate) fn apply(session: Option<&str>, body: &mut Value, betas: &mut Vec<String>) {
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    let Some((id, selection)) = active.as_ref() else { return };
    if session != Some(id) || selection.picks.is_empty() || REFUSED.load(Ordering::Relaxed) || crate::api::experimental_betas_off()
        || !crate::policy_limits::allowed(POLICY) || organization().as_deref() != Some(&selection.organization_uuid) || crate::api::attribution_project::resolve().is_some_and(|r| r.project.is_some()) { return; }
    body["tags"] = encoded(&selection.picks);
    betas.push(BETA.to_string());
}

pub(crate) fn refuse(code:u16, message:&str, betas:&[String]) -> bool {
    code == 400 && betas.iter().any(|b| b == BETA) && message.contains("tags") && !REFUSED.swap(true, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spend_tags_discovery_is_scoped_to_the_organization() {
        let org = "c7f49972-5c51-4665-8a61-139a3893089d";
        assert_eq!(list_request(org), json!({"organizationUuid":org}));
        let mut body = json!({"keys":[{"keyId":org,"name":"Team"}],"sessionTagsReported":true});
        assert_eq!(discovery(&body, 1797261382483), json!({"served":true,"requiredKeys":[],"timestamp":1797261382483_i64}));
        body["keys"][0]["requiredOnChatsAndSessions"] = json!(true);
        assert_eq!(discovery(&body, 1797261400589), json!({"served":true,"requiredKeys":[{"keyId":org,"name":"Team"}],"timestamp":1797261400589_i64}));
        body["sessionTagsReported"] = json!(false);
        assert_eq!(discovery(&body, 1797261382586), json!({"served":false,"timestamp":1797261382586_i64}));
    }

    #[test]
    fn spend_tags_team_ops_round_trip_without_persisting_names() {
        let org = "c7f49972-5c51-4665-8a61-139a3893089d";
        let session = "451dd2d0-ef93-4917-b799-60f75e5f237d";
        let value = "0fc14709-138b-42ae-8979-dbd328799b2d";
        let mut menu = Menu {
            org: org.into(),
            keys: vec![Key { key_id: org.parse().unwrap(), name:"Team".into(), required_on_chats_and_sessions:false }],
            picks: vec![],
        };
        menu.choose(0, &Choice { value_id:value.parse().unwrap(), value:"Ops".into() }).unwrap();
        assert_eq!(change_message(&[], &menu.picks), "Team is now Ops, from your next message.");
        assert_eq!(encoded(&menu.picks), json!({"claude_spend_tag:x_SZclxRRmWKYROaOJMInQ":"D8FHCROLQq6JedvTKHmbLQ"}));
        let mut root = json!({});
        let mut selection = Selection { organization_uuid:menu.org, picks:menu.picks };
        persist(&mut root, session, &selection);
        let ids = root["spendTagsByConversation"][org][session].as_str().unwrap();
        assert_eq!(ids, "c7f49972-5c51-4665-8a61-139a3893089d:0fc14709-138b-42ae-8979-dbd328799b2d");
        assert_eq!(stored_ids(ids).unwrap(), vec![json!({"keyId":org,"valueId":value})]);
        assert_eq!(root["spendTagsLastUsed"][org][org], json!([value]));
        selection.picks.clear();
        persist(&mut root, session, &selection);
        assert_eq!(root["spendTagsByConversation"][org], json!({}));
    }

    #[test]
    fn organization_must_offer_session_tags() {
        let mut body = json!({"keys":[{"keyId":"00000000-0000-0000-0000-000000000000","name":"Cost center"}],"sessionTagsReported":false});
        assert!(matches!(allowed(&body), Err(OFF)));
        body["sessionTagsReported"] = json!(true);
        assert_eq!(allowed(&body).unwrap()[0].name, "Cost center");
        assert!(matches!(allowed(&json!({"sessionTagsReported":true,"keys":[]})), Err(EMPTY)));
        body.as_object_mut().unwrap().remove("sessionTagsReported");
        assert!(matches!(allowed(&body), Err(OFF)));
    }
    #[test]
    fn request_tags_only_send_url_safe_identifiers() {
        let pick = Pick { key_id:uuid::Uuid::nil(), value_id:uuid::Uuid::from_u128(u128::MAX), key_name:"private".into(), value:"private".into() };
        assert_eq!(encoded(&[pick]), json!({"claude_spend_tag:AAAAAAAAAAAAAAAAAAAAAA":"_____________________w"}));
    }
}
