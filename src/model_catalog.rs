pub mod published;

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: &'static str,
    pub id: &'static str,
    pub family: &'static str,
    pub display_name: &'static str,
    pub first_party: &'static str,
    pub bedrock: Option<&'static str>,
    pub vertex: Option<&'static str>,
    pub foundry: Option<&'static str>,
    pub anthropic_aws: Option<&'static str>,
    pub anthropic_google_cloud: Option<&'static str>,
    pub mantle: Option<&'static str>,
    pub gateway: &'static str,
    pub eager_bedrock: bool,
    pub eager_vertex: bool,
    pub native_1m: bool,
    pub fallback_3p: Option<&'static str>,
}

pub const ENTRIES: [Entry; 23] = [
    Entry {
        key: "haiku35",
        id: "claude-3-5-haiku",
        family: "haiku",
        display_name: "Haiku 3.5",
        first_party: "claude-3-5-haiku-20241022",
        bedrock: Some("us.anthropic.claude-3-5-haiku-20241022-v1:0"),
        vertex: Some("claude-3-5-haiku@20241022"),
        foundry: Some("claude-3-5-haiku"),
        anthropic_aws: Some("claude-3-5-haiku-20241022"),
        anthropic_google_cloud: None,
        mantle: None,
        gateway: "claude-3-5-haiku-20241022",
        eager_bedrock: false,
        eager_vertex: true,
        native_1m: false,
        fallback_3p: None,
    },
    Entry {
        key: "haiku45",
        id: "claude-haiku-4-5",
        family: "haiku",
        display_name: "Haiku 4.5",
        first_party: "claude-haiku-4-5-20251001",
        bedrock: Some("us.anthropic.claude-haiku-4-5-20251001-v1:0"),
        vertex: Some("claude-haiku-4-5@20251001"),
        foundry: Some("claude-haiku-4-5"),
        anthropic_aws: Some("claude-haiku-4-5-20251001"),
        anthropic_google_cloud: Some("claude-haiku-4-5-20251001"),
        mantle: Some("anthropic.claude-haiku-4-5"),
        gateway: "claude-haiku-4-5-20251001",
        eager_bedrock: false,
        eager_vertex: false,
        native_1m: false,
        fallback_3p: None,
    },
    Entry {
        key: "haiku55",
        id: "claude-haiku-5-5",
        family: "haiku",
        display_name: "Haiku 5.5",
        first_party: "claude-haiku-5-5",
        bedrock: Some("us.anthropic.claude-haiku-5-5"),
        vertex: Some("claude-haiku-5-5"),
        foundry: Some("claude-haiku-5-5"),
        anthropic_aws: Some("claude-haiku-5-5"),
        anthropic_google_cloud: Some("claude-haiku-5-5"),
        mantle: Some("anthropic.claude-haiku-5-5"),
        gateway: "claude-haiku-5-5",
        eager_bedrock: false,
        eager_vertex: false,
        native_1m: true,
        fallback_3p: Some("claude-haiku-4-5"),
    },
    Entry {
        key: "sonnet35",
        id: "claude-3-5-sonnet",
        family: "sonnet",
        display_name: "Sonnet 3.5",
        first_party: "claude-3-5-sonnet-20241022",
        bedrock: Some("us.anthropic.claude-3-5-sonnet-20241022-v2:0"),
        vertex: Some("claude-3-5-sonnet-v2@20241022"),
        foundry: Some("claude-3-5-sonnet"),
        anthropic_aws: Some("claude-3-5-sonnet-20241022"),
        anthropic_google_cloud: None,
        mantle: None,
        gateway: "claude-3-5-sonnet-20241022",
        eager_bedrock: false,
        eager_vertex: false,
        native_1m: false,
        fallback_3p: None,
    },
    Entry {
        key: "sonnet37",
        id: "claude-3-7-sonnet",
        family: "sonnet",
        display_name: "Sonnet 3.7",
        first_party: "claude-3-7-sonnet-20250219",
        bedrock: Some("us.anthropic.claude-3-7-sonnet-20250219-v1:0"),
        vertex: Some("claude-3-7-sonnet@20250219"),
        foundry: Some("claude-3-7-sonnet"),
        anthropic_aws: Some("claude-3-7-sonnet-20250219"),
        anthropic_google_cloud: None,
        mantle: None,
        gateway: "claude-3-7-sonnet-20250219",
        eager_bedrock: false,
        eager_vertex: false,
        native_1m: false,
        fallback_3p: None,
    },
    Entry {
        key: "sonnet40",
        id: "claude-sonnet-4-0",
        family: "sonnet",
        display_name: "Sonnet 4",
        first_party: "claude-sonnet-4-20250514",
        bedrock: Some("us.anthropic.claude-sonnet-4-20250514-v1:0"),
        vertex: Some("claude-sonnet-4@20250514"),
        foundry: Some("claude-sonnet-4"),
        anthropic_aws: Some("claude-sonnet-4-20250514"),
        anthropic_google_cloud: None,
        mantle: None,
        gateway: "claude-sonnet-4-20250514",
        eager_bedrock: false,
        eager_vertex: true,
        native_1m: false,
        fallback_3p: None,
    },
    Entry {
        key: "sonnet45",
        id: "claude-sonnet-4-5",
        family: "sonnet",
        display_name: "Sonnet 4.5",
        first_party: "claude-sonnet-4-5-20250929",
        bedrock: Some("us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
        vertex: Some("claude-sonnet-4-5@20250929"),
        foundry: Some("claude-sonnet-4-5"),
        anthropic_aws: Some("claude-sonnet-4-5-20250929"),
        anthropic_google_cloud: Some("claude-sonnet-4-5-20250929"),
        mantle: None,
        gateway: "claude-sonnet-4-5-20250929",
        eager_bedrock: false,
        eager_vertex: true,
        native_1m: false,
        fallback_3p: Some("claude-sonnet-4-0"),
    },
    Entry {
        key: "sonnet46",
        id: "claude-sonnet-4-6",
        family: "sonnet",
        display_name: "Sonnet 4.6",
        first_party: "claude-sonnet-4-6",
        bedrock: Some("us.anthropic.claude-sonnet-4-6"),
        vertex: Some("claude-sonnet-4-6"),
        foundry: Some("claude-sonnet-4-6"),
        anthropic_aws: Some("claude-sonnet-4-6"),
        anthropic_google_cloud: Some("claude-sonnet-4-6"),
        mantle: None,
        gateway: "claude-sonnet-4-6",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: false,
        fallback_3p: Some("claude-sonnet-4-5"),
    },
    Entry {
        key: "sonnet5",
        id: "claude-sonnet-5",
        family: "sonnet",
        display_name: "Sonnet 5",
        first_party: "claude-sonnet-5",
        bedrock: Some("us.anthropic.claude-sonnet-5"),
        vertex: Some("claude-sonnet-5"),
        foundry: Some("claude-sonnet-5"),
        anthropic_aws: Some("claude-sonnet-5"),
        anthropic_google_cloud: Some("claude-sonnet-5"),
        mantle: Some("anthropic.claude-sonnet-5"),
        gateway: "claude-sonnet-5",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-sonnet-4-6"),
    },
    Entry {
        key: "sonnet55",
        id: "claude-sonnet-5-5",
        family: "sonnet",
        display_name: "Sonnet 5.5",
        first_party: "claude-sonnet-5-5",
        bedrock: Some("us.anthropic.claude-sonnet-5-5"),
        vertex: Some("claude-sonnet-5-5"),
        foundry: Some("claude-sonnet-5-5"),
        anthropic_aws: Some("claude-sonnet-5-5"),
        anthropic_google_cloud: Some("claude-sonnet-5-5"),
        mantle: Some("anthropic.claude-sonnet-5-5"),
        gateway: "claude-sonnet-5-5",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-sonnet-5"),
    },
    Entry {
        key: "sonnet56",
        id: "claude-sonnet-5-6",
        family: "sonnet",
        display_name: "Sonnet 5.6",
        first_party: "claude-sonnet-5-6",
        bedrock: Some("us.anthropic.claude-sonnet-5-6"),
        vertex: Some("claude-sonnet-5-6"),
        foundry: Some("claude-sonnet-5-6"),
        anthropic_aws: Some("claude-sonnet-5-6"),
        anthropic_google_cloud: Some("claude-sonnet-5-6"),
        mantle: None,
        gateway: "claude-sonnet-5-6",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-sonnet-5-5"),
    },
    Entry {
        key: "opus40",
        id: "claude-opus-4-0",
        family: "opus",
        display_name: "Opus 4",
        first_party: "claude-opus-4-20250514",
        bedrock: Some("us.anthropic.claude-opus-4-20250514-v1:0"),
        vertex: Some("claude-opus-4@20250514"),
        foundry: Some("claude-opus-4"),
        anthropic_aws: Some("claude-opus-4-20250514"),
        anthropic_google_cloud: None,
        mantle: None,
        gateway: "claude-opus-4-20250514",
        eager_bedrock: false,
        eager_vertex: false,
        native_1m: false,
        fallback_3p: None,
    },
    Entry {
        key: "opus41",
        id: "claude-opus-4-1",
        family: "opus",
        display_name: "Opus 4.1",
        first_party: "claude-opus-4-1-20250805",
        bedrock: Some("us.anthropic.claude-opus-4-1-20250805-v1:0"),
        vertex: Some("claude-opus-4-1@20250805"),
        foundry: Some("claude-opus-4-1"),
        anthropic_aws: Some("claude-opus-4-1-20250805"),
        anthropic_google_cloud: None,
        mantle: None,
        gateway: "claude-opus-4-1-20250805",
        eager_bedrock: false,
        eager_vertex: false,
        native_1m: false,
        fallback_3p: None,
    },
    Entry {
        key: "opus45",
        id: "claude-opus-4-5",
        family: "opus",
        display_name: "Opus 4.5",
        first_party: "claude-opus-4-5-20251101",
        bedrock: Some("us.anthropic.claude-opus-4-5-20251101-v1:0"),
        vertex: Some("claude-opus-4-5@20251101"),
        foundry: Some("claude-opus-4-5"),
        anthropic_aws: Some("claude-opus-4-5-20251101"),
        anthropic_google_cloud: Some("claude-opus-4-5-20251101"),
        mantle: None,
        gateway: "claude-opus-4-5-20251101",
        eager_bedrock: false,
        eager_vertex: true,
        native_1m: false,
        fallback_3p: Some("claude-opus-4-1"),
    },
    Entry {
        key: "opus46",
        id: "claude-opus-4-6",
        family: "opus",
        display_name: "Opus 4.6",
        first_party: "claude-opus-4-6",
        bedrock: Some("us.anthropic.claude-opus-4-6-v1"),
        vertex: Some("claude-opus-4-6"),
        foundry: Some("claude-opus-4-6"),
        anthropic_aws: Some("claude-opus-4-6"),
        anthropic_google_cloud: Some("claude-opus-4-6"),
        mantle: None,
        gateway: "claude-opus-4-6",
        eager_bedrock: false,
        eager_vertex: true,
        native_1m: false,
        fallback_3p: Some("claude-opus-4-5"),
    },
    Entry {
        key: "opus47",
        id: "claude-opus-4-7",
        family: "opus",
        display_name: "Opus 4.7",
        first_party: "claude-opus-4-7",
        bedrock: Some("us.anthropic.claude-opus-4-7"),
        vertex: Some("claude-opus-4-7"),
        foundry: Some("claude-opus-4-7"),
        anthropic_aws: Some("claude-opus-4-7"),
        anthropic_google_cloud: Some("claude-opus-4-7"),
        mantle: Some("anthropic.claude-opus-4-7"),
        gateway: "claude-opus-4-7",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-opus-4-6"),
    },
    Entry {
        key: "opus48",
        id: "claude-opus-4-8",
        family: "opus",
        display_name: "Opus 4.8",
        first_party: "claude-opus-4-8",
        bedrock: Some("us.anthropic.claude-opus-4-8"),
        vertex: Some("claude-opus-4-8"),
        foundry: Some("claude-opus-4-8"),
        anthropic_aws: Some("claude-opus-4-8"),
        anthropic_google_cloud: Some("claude-opus-4-8"),
        mantle: Some("anthropic.claude-opus-4-8"),
        gateway: "claude-opus-4-8",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-opus-4-7"),
    },
    Entry {
        key: "opus5",
        id: "claude-opus-5",
        family: "opus",
        display_name: "Opus 5",
        first_party: "claude-opus-5",
        bedrock: Some("us.anthropic.claude-opus-5"),
        vertex: Some("claude-opus-5"),
        foundry: Some("claude-opus-5"),
        anthropic_aws: Some("claude-opus-5"),
        anthropic_google_cloud: Some("claude-opus-5"),
        mantle: Some("anthropic.claude-opus-5"),
        gateway: "claude-opus-5",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-opus-4-8"),
    },
    Entry {
        key: "opus55",
        id: "claude-opus-5-5",
        family: "opus",
        display_name: "Opus 5.5",
        first_party: "claude-opus-5-5",
        bedrock: Some("us.anthropic.claude-opus-5-5"),
        vertex: Some("claude-opus-5-5"),
        foundry: Some("claude-opus-5-5"),
        anthropic_aws: Some("claude-opus-5-5"),
        anthropic_google_cloud: Some("claude-opus-5-5"),
        mantle: Some("anthropic.claude-opus-5-5"),
        gateway: "claude-opus-5-5",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-opus-5"),
    },
    Entry {
        key: "opus56",
        id: "claude-opus-5-6",
        family: "opus",
        display_name: "Opus 5.6",
        first_party: "claude-opus-5-6",
        bedrock: Some("us.anthropic.claude-opus-5-6"),
        vertex: Some("claude-opus-5-6"),
        foundry: Some("claude-opus-5-6"),
        anthropic_aws: Some("claude-opus-5-6"),
        anthropic_google_cloud: Some("claude-opus-5-6"),
        mantle: None,
        gateway: "claude-opus-5-6",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-opus-5-5"),
    },
    Entry {
        key: "fable5",
        id: "claude-fable-5",
        family: "fable",
        display_name: "Fable 5",
        first_party: "claude-fable-5",
        bedrock: Some("us.anthropic.claude-fable-5"),
        vertex: Some("claude-fable-5"),
        foundry: Some("claude-fable-5"),
        anthropic_aws: Some("claude-fable-5"),
        anthropic_google_cloud: Some("claude-fable-5"),
        mantle: Some("anthropic.claude-fable-5"),
        gateway: "claude-fable-5",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-opus-5-5"),
    },
    Entry {
        key: "fable51",
        id: "claude-fable-5-1",
        family: "fable",
        display_name: "Fable 5.1",
        first_party: "claude-fable-5-1",
        bedrock: Some("us.anthropic.claude-fable-5-1"),
        vertex: Some("claude-fable-5-1"),
        foundry: Some("claude-fable-5-1"),
        anthropic_aws: Some("claude-fable-5-1"),
        anthropic_google_cloud: Some("claude-fable-5-1"),
        mantle: Some("anthropic.claude-fable-5-1"),
        gateway: "claude-fable-5-1",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-fable-5"),
    },
    Entry {
        key: "fable52",
        id: "claude-fable-5-2",
        family: "fable",
        display_name: "Fable 5.2",
        first_party: "claude-fable-5-2",
        bedrock: Some("us.anthropic.claude-fable-5-2"),
        vertex: Some("claude-fable-5-2"),
        foundry: Some("claude-fable-5-2"),
        anthropic_aws: Some("claude-fable-5-2"),
        anthropic_google_cloud: Some("claude-fable-5-2"),
        mantle: Some("anthropic.claude-fable-5-2"),
        gateway: "claude-fable-5-2",
        eager_bedrock: true,
        eager_vertex: true,
        native_1m: true,
        fallback_3p: Some("claude-fable-5-1"),
    },
];

const ALIASES: [(&str, &str, &[(&str, &str)]); 4] = [
    ("opus", "claude-opus-5-6", &[("bedrock", "claude-opus-5-6"), ("vertex", "claude-opus-5-6"), ("foundry", "claude-opus-5-6"), ("mantle", "claude-opus-5-5"), ("anthropic_aws", "claude-opus-5-6"), ("gateway", "claude-opus-5-5")]),
    ("sonnet", "claude-sonnet-5-6", &[("bedrock", "claude-sonnet-5-6"), ("vertex", "claude-sonnet-5-6"), ("foundry", "claude-sonnet-5-6"), ("mantle", "claude-sonnet-5-5"), ("anthropic_aws", "claude-sonnet-5-6"), ("gateway", "claude-sonnet-5-5")]),
    ("haiku", "claude-haiku-5-5", &[("bedrock", "claude-haiku-4-5"), ("vertex", "claude-haiku-4-5"), ("foundry", "claude-haiku-4-5"), ("mantle", "claude-haiku-4-5"), ("anthropic_aws", "claude-haiku-4-5"), ("anthropic_google_cloud", "claude-haiku-4-5"), ("gateway", "claude-haiku-4-5")]),
    ("fable", "claude-fable-5-2", &[("gateway", "claude-fable-5")]),
];

pub const LATEST_PER_FAMILY: [(&str, &str); 4] = [("fable", "claude-fable-5-2"), ("opus", "claude-opus-5-6"), ("sonnet", "claude-sonnet-5-6"), ("haiku", "claude-haiku-5-5")];

/// What a name runs on Bedrock in the European Union and the Asia Pacific until
/// the account lists the default version there.
const RESIDENT_DEFAULTS: [(&str, &str); 2] = [("opus", "claude-opus-5-5"), ("sonnet", "claude-sonnet-4-5")];

pub fn by_key(key: &str) -> Option<&'static Entry> {
    ENTRIES.iter().find(|entry| entry.key == key)
}

pub fn by_id(id: &str) -> Option<&'static Entry> {
    ENTRIES.iter().find(|entry| entry.id == id)
}

pub fn key_for(model: &str) -> Option<&'static str> {
    let wanted = crate::model::canonical(model);
    ENTRIES.iter().find(|entry| crate::model::canonical(entry.first_party) == wanted).map(|entry| entry.key)
}

/// The key of a model from any provider's spelling of it: a Bedrock inference
/// profile with any region prefix or version suffix, a Vertex `@date` name, a
/// `[1m]` tag, or the first-party id.
pub fn key_for_spelling(value: &str) -> Option<&'static str> {
    let trimmed = value.trim();
    let bare = match trimmed.len().checked_sub(4).and_then(|cut| trimmed.get(cut..)) {
        Some(tail) if tail.eq_ignore_ascii_case("[1m]") => &trimmed[..trimmed.len() - 4],
        _ => trimmed,
    };
    if let Some(entry) = by_provider_id(bare) {
        return Some(entry.key);
    }
    let name = bare.rsplit('/').next().unwrap_or(bare);
    let name = name.find("anthropic.").map_or(name, |at| &name[at + "anthropic.".len()..]);
    let name = name.split('@').next().unwrap_or(name);
    let name = match name.rfind("-v") {
        Some(at) if name[at + 2..].split(':').all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())) => &name[..at],
        _ => name,
    };
    key_for(name)
}

pub fn by_provider_id(model: &str) -> Option<&'static Entry> {
    let lower = model.to_ascii_lowercase();
    ENTRIES.iter().find(|entry| {
        [Some(entry.first_party), entry.bedrock, entry.vertex, entry.foundry, entry.anthropic_aws, entry.anthropic_google_cloud, entry.mantle, Some(entry.gateway)]
            .into_iter()
            .flatten()
            .any(|id| id.to_ascii_lowercase() == lower)
    })
}

/// The model that an Anthropic id names. An inference profile, an ARN and any
/// other name of a deployment find nothing, because a request sends those as the
/// person wrote them.
pub fn by_anthropic_id(model: &str) -> Option<&'static Entry> {
    let lower = model.trim().to_ascii_lowercase();
    let bare = lower.strip_suffix("[1m]").unwrap_or(&lower);
    if bare.contains("anthropic.") {
        return None;
    }
    by_id(bare).or_else(|| by_provider_id(bare))
}

impl Entry {
    pub fn on(&self, provider: &str) -> Option<&'static str> {
        match provider {
            "firstParty" => Some(self.first_party),
            "bedrock" => self.bedrock,
            "vertex" => self.vertex,
            "foundry" => self.foundry,
            "anthropicAws" => self.anthropic_aws,
            "anthropicGoogleCloud" => self.anthropic_google_cloud,
            "mantle" => self.mantle,
            "gateway" => Some(self.gateway),
            _ => None,
        }
    }
}

pub fn tier_of(key: &str) -> Option<&'static str> {
    match key.trim_end_matches(|c: char| c.is_ascii_digit()) {
        "sonnet" => Some("sonnet"),
        "opus" => Some("opus"),
        "haiku" => Some("haiku"),
        _ => None,
    }
}

pub fn older_in_tier(key: &str, tier: &str, inclusive: bool) -> Vec<&'static str> {
    let Some(at) = ENTRIES.iter().position(|entry| entry.key == key) else { return Vec::new() };
    let end = if inclusive { at + 1 } else { at };
    ENTRIES[..end].iter().rev().filter(|entry| tier_of(entry.key) == Some(tier)).map(|entry| entry.key).collect()
}

pub fn alias_default(family: &str, provider: &str) -> Option<&'static str> {
    let (_, default, per_provider) = ALIASES.iter().find(|(name, _, _)| *name == family)?;
    Some(per_provider.iter().find(|(name, _)| *name == provider).map_or(*default, |(_, id)| *id))
}

/// The Bedrock prefixes that keep a request inside the same area as `prefix`:
/// the European Union or the Asia Pacific. Other prefixes have no such area.
pub fn resident_prefixes(prefix: &str) -> &'static [&'static str] {
    match prefix {
        "eu" => &["eu"],
        "apac" | "jp" | "au" => &["apac", "jp", "au"],
        _ => &[],
    }
}

/// The version a name runs on Bedrock. A default that only a `global.` profile
/// would serve does not take over an account in the European Union or the Asia
/// Pacific.
pub fn bedrock_default(family: &str, prefix: &str, profiles: &[String]) -> Option<&'static str> {
    let newest = alias_default(family, "bedrock")?;
    let area = resident_prefixes(prefix);
    let listed = profiles.iter().any(|id| {
        area.iter().any(|near| id.starts_with(&format!("{near}."))) && crate::api::bedrock_profiles::names(id, newest)
    });
    match RESIDENT_DEFAULTS.iter().find(|(name, _)| *name == family) {
        Some((_, older)) if !area.is_empty() && !listed => Some(older),
        _ => Some(newest),
    }
}

pub fn alias_overridden_on(family: &str, provider: &str) -> bool {
    ALIASES.iter().any(|(name, _, per_provider)| *name == family && per_provider.iter().any(|(name, id)| *name == provider && !id.is_empty()))
}

pub fn catalog_provider(lane: &str) -> &'static str {
    match lane {
        "bedrock" => "bedrock",
        "vertex" => "vertex",
        "foundry" => "foundry",
        "anthropicAws" => "anthropic_aws",
        "anthropicGoogleCloud" => "anthropic_google_cloud",
        "mantle" => "mantle",
        "gateway" => "gateway",
        _ => "first_party",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_ladders_walk_the_catalog_order() {
        assert_eq!(older_in_tier("sonnet45", "sonnet", false), ["sonnet40", "sonnet37", "sonnet35"]);
        assert_eq!(older_in_tier("opus55", "opus", false), ["opus5", "opus48", "opus47", "opus46", "opus45", "opus41", "opus40"]);
        assert_eq!(older_in_tier("haiku45", "haiku", true), ["haiku45", "haiku35"]);
    }

    #[test]
    fn every_provider_spelling_finds_its_key() {
        assert_eq!(key_for_spelling("us.anthropic.claude-opus-4-1-20250805-v1:0"), Some("opus41"));
        assert_eq!(key_for_spelling("apac.anthropic.claude-sonnet-4-5-20250929-v1:0[1M]"), Some("sonnet45"));
        assert_eq!(key_for_spelling("claude-opus-4-5@20251101"), Some("opus45"));
        assert_eq!(key_for_spelling("global.anthropic.claude-haiku-5-5"), Some("haiku55"));
        assert_eq!(key_for_spelling("eu.anthropic.claude-opus-5-5-v1"), Some("opus55"));
        assert_eq!(key_for_spelling("arn:aws:bedrock:us-east-1:1:application-inference-profile/abc"), None);
        assert_eq!(key_for_spelling("my-deployment"), None);
    }

    #[test]
    fn aliases_step_down_per_provider() {
        assert_eq!(alias_default("sonnet", "mantle"), Some("claude-sonnet-5-5"));
        assert_eq!(alias_default("sonnet", "first_party"), Some("claude-sonnet-5-6"));
        assert_eq!(alias_default("fable", "gateway"), Some("claude-fable-5"));
    }
}
