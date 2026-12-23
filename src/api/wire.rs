use serde_json::{json, Value};

use super::SystemBlock;

pub const CCH_PLACEHOLDER: &str = "cch=00000;";

pub fn first_party() -> bool {
    crate::tips::first_party_backend()
}

pub fn hint_headers() -> bool {
    if let Some(explicit) = crate::config::env_flag("CLAUDE_CODE_GATEWAY_HINT_HEADERS") {
        return explicit;
    }
    if first_party() {
        return true;
    }
    crate::tips::provider() == "firstParty"
        && matches!(crate::config::growthbook_feature("tengu_splendid_sutton"), Some(Value::Bool(true)))
}

pub fn managed_settings_checksum(profile_base_url: Option<&str>) -> Option<String> {
    if !hint_headers() || crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_some() {
        return None;
    }
    let provider = crate::tips::provider();
    let base_url = crate::runtime_env::var("ANTHROPIC_BASE_URL").ok();
    if !matches!(provider, "gateway" | "firstParty") || anthropic_endpoint(provider, base_url.as_deref(), profile_base_url) {
        return None;
    }
    let policy = crate::managed_settings::resolve()?;
    checksum_requested(&policy).then(|| crate::managed_settings::checksum(&policy))
}

fn checksum_requested(policy: &serde_json::Map<String, Value>) -> bool {
    const NAME: &str = "CLAUDE_CODE_GATEWAY_HINT_HEADERS";
    let Some(env) = policy.get("env").and_then(Value::as_object) else { return false };
    match env.get(NAME).or_else(|| env.iter().find(|(key, _)| key.to_uppercase() == NAME).map(|(_, value)| value)) {
        Some(Value::Bool(on)) => *on,
        Some(Value::String(text)) => matches!(text.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        _ => false,
    }
}

pub(super) fn anthropic_url(url: &str) -> bool {
    url == "https://api.anthropic.com" || reqwest::Url::parse(url).is_ok_and(|parsed| parsed.host_str() == Some("api.anthropic.com") && parsed.port().is_none())
}

fn anthropic_endpoint(provider: &str, base_url: Option<&str>, profile_base_url: Option<&str>) -> bool {
    if provider != "firstParty" || !base_url.filter(|url| !url.is_empty()).is_none_or(anthropic_url) {
        return false;
    }
    base_url.is_some() || profile_base_url.is_none_or(anthropic_url)
}

pub fn first_party_betas() -> bool {
    !super::experimental_betas_off()
        && matches!(crate::tips::provider(), "firstParty" | "anthropicAws" | "anthropicGoogleCloud" | "foundry")
}

pub fn thinking_token_count() -> bool {
    !super::experimental_betas_off()
        && matches!(crate::tips::provider(), "firstParty" | "anthropicAws" | "anthropicGoogleCloud")
}

pub fn kept_reminders() -> bool {
    let own_url = match crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|value| !value.is_empty()) {
        None => true,
        Some(url) => reqwest::Url::parse(&url).is_ok_and(|url| url.host_str() == Some("api.anthropic.com") && url.port().is_none()),
    };
    first_party_betas() && crate::tips::provider() == "firstParty" && own_url
}

pub fn global_cache_scope() -> bool {
    first_party_betas() && first_party_base_url() && matches!(crate::tips::provider(), "firstParty" | "anthropicAws")
}

pub fn first_party_extras() -> bool {
    first_party_betas() && first_party()
}

pub(crate) fn first_party_base_url() -> bool {
    if crate::runtime_env::var("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL").is_ok_and(|value| !value.is_empty()) {
        return true;
    }
    match crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|value| !value.is_empty()) {
        None => true,
        Some(url) => reqwest::Url::parse(&url).is_ok_and(|url| url.host_str() == Some("api.anthropic.com") && url.port().is_none()),
    }
}

const TTL_SOURCES: [&str; 4] = ["repl_main_thread*", "sdk", "auto_mode", "memdir_relevance"];

fn source_listed<'a>(source: &str, list: impl IntoIterator<Item = &'a str>) -> bool {
    list.into_iter().any(|entry| match entry.strip_suffix('*') {
        Some(prefix) => source.starts_with(prefix),
        None => source == entry,
    })
}

pub fn cache_ttl_1h(main: bool, subscriber: bool) -> bool {
    agent_cache_ttl_1h(main, subscriber, None)
}

pub fn cache_ttl_1h_ignoring_overage(main: bool, subscriber: bool) -> bool {
    ttl_1h(main_source(main), subscriber, false, None)
}

pub fn agent_cache_ttl_1h(main: bool, subscriber: bool, agent_ttl: Option<&str>) -> bool {
    source_ttl_1h(main_source(main), subscriber, agent_ttl)
}

fn main_source(main: bool) -> &'static str {
    match (main, crate::transcript::interactive()) {
        (true, true) => "repl_main_thread",
        (true, false) => "sdk",
        (false, _) => "agent",
    }
}

fn in_overage(subscriber: bool) -> bool {
    subscriber
        && (crate::quota_state::current().is_using_overage
            || crate::quota_state::grace_zone().is_some_and(|zone| zone.extra_usage_status.is_some())
                && crate::config::growthbook_feature("tengu_buzzing_kahn") == Some(Value::Bool(true)))
}

pub fn source_ttl_1h(source: &str, subscriber: bool, agent_ttl: Option<&str>) -> bool {
    ttl_1h(source, subscriber, in_overage(subscriber), agent_ttl)
}

fn ttl_1h(source: &str, subscriber: bool, overage: bool, agent_ttl: Option<&str>) -> bool {
    let truthy = crate::env_registry::env_bool;
    if truthy("FORCE_PROMPT_CACHING_5M") {
        return false;
    }
    let main = source_listed(source, TTL_SOURCES);
    let explicit = if main { "CLAUDE_CODE_PROMPT_CACHE_TTL" } else { "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL" };
    if let Ok(ttl) = crate::runtime_env::var(explicit) {
        return ttl == "1h";
    }
    let key = if main { "promptCacheTtl" } else { "subagentPromptCacheTtl" };
    if let Some(ttl) = crate::config::settings_sources().into_iter().rev().find_map(|(_, source)| source.get(key).cloned()) {
        return ttl.as_str() == Some("1h");
    }
    if let Some(ttl) = agent_ttl.filter(|ttl| !(overage && *ttl == "1h")) {
        return ttl == "1h";
    }
    if truthy("ENABLE_PROMPT_CACHING_1H") || (crate::tips::provider() == "bedrock" && truthy("ENABLE_PROMPT_CACHING_1H_BEDROCK")) {
        return true;
    }
    if !subscriber || overage {
        return false;
    }
    // The rollout's value replaces the default list; one without an
    // `allowlist` allows nothing.
    match crate::config::growthbook_feature("tengu_prompt_cache_1h_config") {
        Some(config) => {
            let list = config.get("allowlist").and_then(Value::as_array).cloned().unwrap_or_default();
            source_listed(source, list.iter().filter_map(Value::as_str))
        }
        None => source_listed(source, TTL_SOURCES),
    }
}

pub fn messages_ttl_1h(system_1h: bool) -> bool {
    system_1h && crate::runtime_env::var("CLAUDE_CODE_MESSAGES_PROMPT_CACHE_TTL").as_deref() != Ok("5m")
}

pub fn cache_control(ttl_1h: bool, global: bool) -> Value {
    let mut control = json!({"type": "ephemeral"});
    if ttl_1h {
        control["ttl"] = json!("1h");
    }
    if global {
        control["scope"] = json!("global");
    }
    control
}

pub fn shape_system(system: &[SystemBlock], global: bool, ttl_1h: bool) -> Option<Vec<Value>> {
    if let Some(boundary) = system.iter().position(|b| b.text == crate::prompt::DYNAMIC_BOUNDARY) {
        let header = |b: &SystemBlock| b.text.starts_with("x-anthropic-billing-header:");
        let prefix = |b: &SystemBlock| crate::prompt::CLI_PREFIXES.contains(&b.text.as_str());
        let join = |items: &[SystemBlock]| items.iter().filter(|b| !header(b) && !prefix(b) && !b.text.is_empty())
            .map(|b| b.text.as_str()).collect::<Vec<_>>().join("\n\n");
        let mut body = Vec::new();
        crate::prompt::marked_body(&mut body, &join(&system[..boundary]), &join(&system[boundary + 1..]), global);
        let split = global || body.len() == 2;
        let mut out = Vec::new();
        if let Some(b) = system.iter().find(|b| header(b)) { out.push(json!(b)); }
        if let Some(b) = system.iter().find(|b| prefix(b)) {
            let mut prefix = json!({"type":"text", "text":b.text});
            if !split { prefix["cache_control"] = cache_control(ttl_1h, false); }
            out.push(prefix);
        }
        for mut b in body {
            if let Some(cache) = b.cache_control.as_mut() {
                if ttl_1h {
                    *cache = cache_control(true, cache["scope"] == "global");
                }
            }
            out.push(json!(b));
        }
        return Some(out);
    }
    if !global && !ttl_1h {
        return None;
    }
    // The billing block is absent when the attribution header is turned
    // off; every cached block still takes the TTL.
    let billing = system.iter().find(|block| block.text.starts_with("x-anthropic-billing-header:"));
    let identity = system.iter().find(|block| crate::prompt::CLI_PREFIXES.contains(&block.text.as_str()));
    let rest: Vec<&SystemBlock> = system
        .iter()
        .filter(|block| !block.text.starts_with("x-anthropic-billing-header:") && !crate::prompt::CLI_PREFIXES.contains(&block.text.as_str()))
        .collect();
    let block = |text: &str, control: Option<Value>| {
        let mut value = json!({"type": "text", "text": text});
        if let Some(control) = control {
            value["cache_control"] = control;
        }
        value
    };
    let mut out: Vec<Value> = billing.map(|billing| block(&billing.text, None)).into_iter().collect();
    // With the static boundary present the static half keeps the global
    // scope whatever tools go up front.
    let boundary = global.then(|| rest.first().and_then(|first| crate::prompt::static_boundary(&first.text))).flatten();
    match boundary {
        Some(at) => {
            if let Some(identity) = identity {
                out.push(block(&identity.text, None));
            }
            let first = &rest[0].text;
            out.push(block(&first[..at], Some(cache_control(ttl_1h, true))));
            let mut dynamic = first[at + 2..].to_string();
            for extra in &rest[1..] {
                dynamic.push('\n');
                dynamic.push_str(&extra.text);
            }
            out.push(block(&dynamic, Some(cache_control(ttl_1h, false))));
        }
        None if global => {
            if let Some(identity) = identity {
                out.push(block(&identity.text, Some(cache_control(ttl_1h, false))));
            }
            let joined = rest.iter().map(|block| block.text.as_str()).collect::<Vec<_>>().join("\n");
            if !joined.is_empty() {
                out.push(block(&joined, Some(cache_control(ttl_1h, false))));
            }
        }
        // Without the global scope the blocks keep their own shape; only
        // the cached ones take the TTL.
        None => {
            return Some(
                system
                    .iter()
                    .map(|item| block(&item.text, item.cache_control.as_ref().map(|_| cache_control(ttl_1h, false))))
                    .collect(),
            )
        }
    }
    Some(out)
}

pub fn sign(mut body: Vec<u8>) -> Vec<u8> {
    let placeholder = CCH_PLACEHOLDER.as_bytes();
    let Some(at) = find(&body, placeholder, 0) else {
        return body;
    };
    let digest = xxh64(&preimage(&body), CCH_SEED) & 0xF_FFFF;
    let hex = format!("{digest:05x}");
    body[at + 4..at + 9].copy_from_slice(hex.as_bytes());
    body
}

/// The first place at or after `from` where `needle` starts. Candidates are
/// the places of the needle's least common byte (by a rough rank for JSON
/// text), found eight bytes at a time, so the body is not validated as UTF-8
/// or searched byte by byte.
pub(crate) fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let rest = haystack.get(from..)?;
    if needle.is_empty() {
        return Some(from);
    }
    let rank = |byte: u8| match byte {
        b'"' | b',' | b':' | b' ' | b'\\' | b'.' | b'/' => 3,
        b'a'..=b'z' => 2,
        b'A'..=b'Z' | b'0'..=b'9' => 1,
        _ => 0,
    };
    let pivot = (0..needle.len()).min_by_key(|index| rank(needle[*index])).unwrap_or(0);
    let mut at = pivot;
    while let Some(found) = find_byte(rest, needle[pivot], at) {
        let start = found - pivot;
        if rest[start..].starts_with(needle) {
            return Some(start + from);
        }
        at = found + 1;
    }
    None
}

/// The first index at or after `at` holding `byte`.
fn find_byte(bytes: &[u8], byte: u8, mut at: usize) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let spread = LO * u64::from(byte);
    while at + 8 <= bytes.len() {
        let word = u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes")) ^ spread;
        // The lowest marked byte is the first zero; a borrow can only mark bytes above it.
        let zero = word.wrapping_sub(LO) & !word & HI;
        if zero != 0 {
            return Some(at + (zero.trailing_zeros() / 8) as usize);
        }
        at += 8;
    }
    bytes.get(at..)?.iter().position(|candidate| *candidate == byte).map(|found| at + found)
}

fn preimage(body: &[u8]) -> Vec<u8> {
    let model = b"\"model\":\"";
    let model_value = find(body, model, 0).map(|at| at + model.len()).map(|start| {
        let mut end = start;
        while end < body.len() && body[end] != b'"' {
            end += if body[end] == b'\\' { 2 } else { 1 };
        }
        start..end.min(body.len())
    });
    let tokens = b"\"max_tokens\":";
    let max_tokens = find(body, tokens, 0).and_then(|start| {
        let mut end = start + tokens.len();
        while end < body.len() && body[end].is_ascii_digit() {
            end += 1;
        }
        (body.get(end) == Some(&b',')).then_some(start..end + 1)
    });
    let mut cuts: Vec<std::ops::Range<usize>> = [model_value, max_tokens].into_iter().flatten().collect();
    cuts.sort_by_key(|cut| cut.start);
    let mut out = Vec::with_capacity(body.len());
    let mut kept = 0;
    for cut in cuts {
        out.extend_from_slice(&body[kept..cut.start]);
        kept = cut.end;
    }
    out.extend_from_slice(&body[kept..]);
    out
}

const CCH_SEED: u64 = 0x4d65_9218_e32a_3268;
const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

fn round(acc: u64, input: u64) -> u64 {
    acc.wrapping_add(input.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1)
}

fn merge(acc: u64, value: u64) -> u64 {
    (acc ^ round(0, value)).wrapping_mul(P1).wrapping_add(P4)
}

fn read64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

fn xxh64(data: &[u8], seed: u64) -> u64 {
    let len = data.len();
    let mut at = 0;
    let mut hash = if len >= 32 {
        let mut v = [seed.wrapping_add(P1).wrapping_add(P2), seed.wrapping_add(P2), seed, seed.wrapping_sub(P1)];
        while at + 32 <= len {
            for (lane, acc) in v.iter_mut().enumerate() {
                *acc = round(*acc, read64(data, at + lane * 8));
            }
            at += 32;
        }
        let mut hash = v[0]
            .rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18));
        for lane in v {
            hash = merge(hash, lane);
        }
        hash
    } else {
        seed.wrapping_add(P5)
    };
    hash = hash.wrapping_add(len as u64);
    while at + 8 <= len {
        hash ^= round(0, read64(data, at));
        hash = hash.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        at += 8;
    }
    if at + 4 <= len {
        hash ^= u64::from(u32::from_le_bytes(data[at..at + 4].try_into().unwrap())).wrapping_mul(P1);
        hash = hash.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        at += 4;
    }
    for &byte in &data[at..] {
        hash ^= u64::from(byte).wrapping_mul(P5);
        hash = hash.rotate_left(11).wrapping_mul(P1);
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(P2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(P3);
    hash ^ (hash >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_gives_the_first_match_a_plain_search_gives() {
        let naive = |haystack: &[u8], needle: &[u8], from: usize| {
            haystack.get(from..).and_then(|rest| rest.windows(needle.len()).position(|window| window == needle)).map(|at| at + from)
        };
        let body = br#"{"model":"m","max_tokens":5,"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=1; cch=00000;"}],"x":"cch=0000 cch=00000;"}"#;
        let mut haystacks: Vec<Vec<u8>> = vec![body.to_vec(), b"\xff\xfe\"model\":\"\xc3".to_vec(), Vec::new(), b"cch=00000;".to_vec()];
        for offset in 0..20 {
            let mut padded = vec![b'c'; offset];
            padded.extend_from_slice(b"ch=0000cch=00000;cc");
            haystacks.push(padded);
        }
        let needles: [&[u8]; 6] = [CCH_PLACEHOLDER.as_bytes(), b"\"model\":\"", b"\"max_tokens\":", b"x-anthropic-billing-header: ", b"\"x-anthropic-billing-header: ", b"c"];
        for haystack in &haystacks {
            for needle in needles {
                for from in 0..=haystack.len() + 1 {
                    assert_eq!(find(haystack, needle, from), naive(haystack, needle, from), "{:?} {:?} {from}", String::from_utf8_lossy(haystack), String::from_utf8_lossy(needle));
                }
            }
        }
    }

    #[test]
    fn the_settings_checksum_goes_where_admins_ask_and_anthropic_is_not_the_endpoint() {
        let policy = |value: Value| json!({"env": {"CLAUDE_CODE_GATEWAY_HINT_HEADERS": value}, "model": "x"}).as_object().cloned().unwrap();
        assert!(checksum_requested(&policy(json!("1"))));
        assert!(checksum_requested(&policy(json!(" Yes "))));
        assert!(!checksum_requested(&policy(json!("0"))));
        assert!(!checksum_requested(&serde_json::Map::new()));
        assert!(!anthropic_endpoint("firstParty", None, Some("https://gateway.example.com")));
        assert!(anthropic_endpoint("firstParty", None, None));
        assert!(anthropic_endpoint("firstParty", None, Some("https://api.anthropic.com/")));
        assert!(anthropic_endpoint("firstParty", Some("https://api.anthropic.com"), Some("https://gateway.example.com")), "an explicit Anthropic base URL wins");
        assert!(!anthropic_endpoint("firstParty", Some("https://llm.example.com"), None));
        assert!(!anthropic_endpoint("gateway", None, None));
    }

    #[test]
    fn xxhash_matches_bun() {
        assert_eq!(xxh64(b"", 0), 0xef46_db37_51d8_e999);
        assert_eq!(xxh64(b"abc", 0), 0x44bc_2cf5_ad77_0999);
        assert_eq!(xxh64(b"0123456789abcdef0123456789abcdef!", 0), 0x8aff_f4da_ac4e_677e);
        assert_eq!(xxh64(b"0123456789abcdef0123456789abcdef!", CCH_SEED), 0xd33c_873a_2a14_c7d4);
    }

    #[test]
    fn signs_the_billing_placeholder() {
        let body = "{\"model\":\"claude-haiku-5-5\",\"messages\":[{\"role\":\"user\",\"content\":\"h\u{e9}llo \u{2192}\"}],\"system\":[{\"type\":\"text\",\"text\":\"x-anthropic-billing-header: cc_version=2.1.309.b01; cc_entrypoint=sdk-cli; cch=00000;\"}],\"max_tokens\":128000,\"stream\":true}";
        let signed = String::from_utf8(sign(body.as_bytes().to_vec())).unwrap();
        assert!(signed.contains("cch=2030d;"), "{signed}");
        assert_eq!(signed.len(), body.len());
    }

    #[test]
    fn leaves_unsigned_bodies_alone() {
        let body = b"{\"model\":\"m\",\"max_tokens\":1}".to_vec();
        assert_eq!(sign(body.clone()), body);
    }

    fn harness(billing: bool, body: &str) -> Vec<SystemBlock> {
        let mut system = Vec::new();
        if billing {
            system.push(SystemBlock::text("x-anthropic-billing-header: cc_version=2.1.337.abc; cc_entrypoint=cli;"));
        }
        system.push(SystemBlock::cached(crate::prompt::IDENTITY));
        system.push(SystemBlock::cached(body));
        system.push(SystemBlock::text("appended"));
        system
    }

    fn controls(shaped: &[Value]) -> Vec<Value> {
        shaped.iter().filter_map(|block| block.get("cache_control").cloned()).collect()
    }

    #[test]
    fn every_cached_system_block_takes_the_hour_without_the_billing_block() {
        for global in [false, true] {
            let shaped = shape_system(&harness(false, "custom body"), global, true).expect("a 1h request is shaped");
            assert!(shaped.iter().all(|block| !block["text"].as_str().unwrap().starts_with("x-anthropic-billing-header:")));
            let controls = controls(&shaped);
            assert_eq!(controls.len(), 2, "global={global}: {shaped:?}");
            assert!(controls.iter().all(|control| control["ttl"] == "1h"), "global={global}: {shaped:?}");
        }
        let with_billing = shape_system(&harness(true, "custom body"), true, true).unwrap();
        assert!(with_billing[0].get("cache_control").is_none());
        assert_eq!(controls(&with_billing).len(), 2);
        assert!(shape_system(&harness(false, "custom body"), false, false).is_none(), "5m without the global scope keeps the blocks as built");
    }

    #[test]
    fn replayed_system_keeps_the_same_hour_cache_key_order() {
        let system = [
            SystemBlock::text("static rules"),
            SystemBlock::text(crate::prompt::DYNAMIC_BOUNDARY),
            SystemBlock::text("dynamic rules"),
        ];
        let shaped = shape_system(&system, true, true).unwrap();
        assert_eq!(shaped[0]["cache_control"].to_string(), r#"{"type":"ephemeral","ttl":"1h","scope":"global"}"#);
    }

    #[test]
    fn the_static_half_keeps_the_global_scope_at_its_boundary() {
        let body = "intro\n# Harness\nstatic rules\n\ndynamic part";
        let shaped = shape_system(&harness(true, body), true, false).unwrap();
        let global: Vec<&Value> = shaped.iter().filter(|block| block["cache_control"]["scope"] == "global").collect();
        assert_eq!(global.len(), 1, "{shaped:?}");
        assert_eq!(global[0]["text"], "intro\n# Harness\nstatic rules");
        assert!(shaped.iter().any(|block| block["text"].as_str().is_some_and(|text| text.starts_with("dynamic part"))));
    }

    #[test]
    fn an_agents_own_cache_ttl_decides_when_no_setting_does() {
        if !crate::runtime_env::alone("api::wire::tests::an_agents_own_cache_ttl_decides_when_no_setting_does") { return; }
        assert!(source_ttl_1h("agent", false, Some("1h")));
        assert!(!source_ttl_1h("agent", true, Some("5m")));
        assert!(!source_ttl_1h("agent", false, None));
    }

    #[test]
    fn overage_holds_an_agents_hour_and_the_subscriber_hour_to_five_minutes() {
        if !crate::runtime_env::alone("api::wire::tests::overage_holds_an_agents_hour_and_the_subscriber_hour_to_five_minutes") { return; }
        assert!(ttl_1h("agent", true, false, Some("1h")));
        assert!(!ttl_1h("agent", true, true, Some("1h")));
        assert!(!ttl_1h("agent", true, true, Some("5m")));
        assert!(!ttl_1h("repl_main_thread", true, true, None));
        assert!(!ttl_1h("sdk", true, true, None));
    }
}
