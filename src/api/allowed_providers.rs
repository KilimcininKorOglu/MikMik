use reqwest::Url;
use serde_json::Value;

const PROVIDER_NAMES: [&str; 8] = ["anthropic", "customEndpoint", "bedrock", "vertex", "foundry", "anthropicAws", "mantle", "gateway"];

fn label(provider: &str) -> &'static str {
    match provider {
        "bedrock" => "Amazon Bedrock",
        "vertex" => "Google Vertex AI",
        "foundry" => "Microsoft Foundry",
        "anthropicAws" => "Claude Platform on AWS",
        "anthropicGoogleCloud" => "Claude Platform on Google Cloud",
        "mantle" => "Amazon Bedrock (Mantle)",
        "gateway" => "Cloud gateway",
        _ => "",
    }
}

fn selector(provider: &str) -> &'static str {
    match provider {
        "bedrock" => "CLAUDE_CODE_USE_BEDROCK",
        "foundry" => "CLAUDE_CODE_USE_FOUNDRY",
        "anthropicAws" => "CLAUDE_CODE_USE_ANTHROPIC_AWS",
        "anthropicGoogleCloud" => "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
        "mantle" => "CLAUDE_CODE_USE_MANTLE",
        "vertex" => "CLAUDE_CODE_USE_VERTEX",
        _ => "",
    }
}

fn list_name(provider: &str) -> &str {
    if provider == "firstParty" { "anthropic" } else { provider }
}

fn admitted_label(name: &str) -> String {
    match name {
        "anthropic" => "Anthropic API".into(),
        "customEndpoint" => "a custom endpoint (LLM gateway or proxy)".into(),
        other if !label(other).is_empty() => label(other).into(),
        other => other.into(),
    }
}

fn provider_label(provider: &str) -> String {
    if provider == "firstParty" { "the Anthropic API".into() } else { label(provider).into() }
}

#[derive(Clone, Debug)]
struct Override {
    variable: String,
    env_key: Option<String>,
    value: String,
    pin_variables: Vec<&'static str>,
    url_pin: bool,
}

#[derive(Clone, Debug)]
struct Route {
    provider: &'static str,
    name: String,
    overrides: Vec<Override>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Reason {
    NotListed,
    Endpoint,
}

#[derive(Clone, Debug)]
struct Refused {
    route: Route,
    reason: Reason,
    over: Option<Override>,
}

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().filter(|value| !value.is_empty())
}

fn truthy(name: &str) -> bool {
    crate::config::env_flag(name).unwrap_or(false)
}

fn own_var(name: &'static str, value: Option<String>) -> Vec<Override> {
    value.map(|value| Override { variable: name.into(), env_key: Some(name.into()), value, pin_variables: vec![name], url_pin: false }).into_iter().collect()
}

fn anthropic_host(url: &Url) -> bool {
    url.host_str().is_some_and(|host| host.trim_end_matches('.') == "api.anthropic.com")
}

fn anthropic_https(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| url.scheme() == "https" && anthropic_host(&url))
}

fn socket() -> Vec<Override> {
    env("ANTHROPIC_UNIX_SOCKET").map(|value| Override { variable: "ANTHROPIC_UNIX_SOCKET".into(), env_key: Some("ANTHROPIC_UNIX_SOCKET".into()), value, pin_variables: Vec::new(), url_pin: false }).into_iter().collect()
}

fn first_party() -> Vec<Override> {
    if env("ANTHROPIC_UNIX_SOCKET").is_some() {
        return Vec::new();
    }
    if let Some(base) = env("ANTHROPIC_BASE_URL") {
        return if anthropic_https(&base) { Vec::new() } else { own_var("ANTHROPIC_BASE_URL", Some(base)) };
    }
    env("CLAUDE_CODE_API_BASE_URL").filter(|api| !anthropic_https(api)).map_or_else(Vec::new, |api| own_var("CLAUDE_CODE_API_BASE_URL", Some(api)))
}

fn gateway() -> Vec<Override> {
    let Some(url) = env("ANTHROPIC_BASE_URL") else { return Vec::new() };
    let named = policy_str("forceLoginGatewayUrl").is_some_and(|named| normalized(&named) == normalized(&url));
    if named {
        return Vec::new();
    }
    vec![Override { variable: "ANTHROPIC_BASE_URL".into(), env_key: Some("ANTHROPIC_BASE_URL".into()), value: url, pin_variables: vec!["ANTHROPIC_BASE_URL"], url_pin: true }]
}

fn normalized(url: &str) -> Option<String> {
    Url::parse(url.trim()).ok().map(|url| url.as_str().trim_end_matches('/').to_string())
}

#[derive(Clone, Copy, PartialEq)]
enum Verdict {
    Own,
    Insecure,
    Foreign,
    Unparsable,
}

const AWS_REGION: &str = r"[a-z]{2,4}(?:-[a-z]{2,5})?-[a-z]+-\d+";
const AWS_DOMAINS: &str = r"(?:amazonaws\.com|api\.aws|amazonaws\.com\.cn|amazonaws\.eu|c2s\.ic\.gov|sc2s\.sgov\.gov|cloud\.adc-e\.uk|csp\.hci\.ic\.gov|amazonaws\.com|api\.aws)";
const GCP_LOCATION: &str = r"[a-z]+(?:-[a-z]+\d+)?";

fn own_host(provider: &str, host: &str) -> bool {
    fn aws(service: &str) -> String {
        format!(r"^(?:vpce-[a-z0-9-]+\.)?{service}(?:-fips)?\.{AWS_REGION}\.(?:vpce\.)?{AWS_DOMAINS}$")
    }
    let pattern = match provider {
        "bedrock" => {
            static BEDROCK: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(&aws("bedrock(?:-runtime)?")).unwrap());
            return BEDROCK.is_match(host);
        }
        "mantle" => aws("bedrock-mantle"),
        "anthropicAws" => aws("aws-external-anthropic"),
        "vertex" => format!(r"^(?:aiplatform|{GCP_LOCATION}-aiplatform|aiplatform\.{GCP_LOCATION}\.rep|[a-z0-9-]+\.p)\.googleapis\.com$"),
        "anthropicGoogleCloud" => format!(r"^(?:claude|claude\.{GCP_LOCATION}\.rep|[a-z0-9-]+\.p)\.googleapis\.com$"),
        "foundry" => r"^[a-z0-9-]{2,64}\.(?:services\.ai|cognitiveservices|openai)\.azure\.(?:com|us|cn)$".into(),
        _ => return false,
    };
    regex::Regex::new(&pattern).is_ok_and(|pattern| pattern.is_match(host))
}

fn verdict(provider: &str, url: &str) -> Verdict {
    let Ok(parsed) = Url::parse(url) else { return Verdict::Unparsable };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if !own_host(provider, host.trim_end_matches('.')) {
        return Verdict::Foreign;
    }
    if parsed.scheme() == "https" { Verdict::Own } else { Verdict::Insecure }
}

pub(super) fn own_bedrock_endpoint(url: Option<&str>) -> bool {
    url.is_none_or(|url| verdict("bedrock", url) == Verdict::Own)
}

fn endpoint_variables(provider: &str) -> &'static [&'static str] {
    match provider {
        "bedrock" => &["ANTHROPIC_BEDROCK_BASE_URL", "AWS_ENDPOINT_URL_BEDROCK_RUNTIME", "AWS_ENDPOINT_URL_BEDROCK", "AWS_ENDPOINT_URL"],
        "mantle" => &["ANTHROPIC_BEDROCK_MANTLE_BASE_URL"],
        "anthropicAws" => &["ANTHROPIC_AWS_BASE_URL"],
        "vertex" => &["ANTHROPIC_VERTEX_BASE_URL"],
        "anthropicGoogleCloud" => &["ANTHROPIC_GOOGLE_CLOUD_BASE_URL"],
        "foundry" => &["ANTHROPIC_FOUNDRY_BASE_URL", "ANTHROPIC_FOUNDRY_RESOURCE"],
        _ => &[],
    }
}

fn url_of(variable: &str, value: &str) -> String {
    if variable == "ANTHROPIC_FOUNDRY_RESOURCE" { format!("https://{value}.services.ai.azure.com") } else { value.to_string() }
}

fn foreign_endpoints(provider: &str) -> Vec<(&'static str, String, Verdict)> {
    foreign_endpoints_in(provider, &env)
}

fn foreign_endpoints_in(provider: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Vec<(&'static str, String, Verdict)> {
    endpoint_variables(provider)
        .iter()
        .filter_map(|variable| {
            let url = url_of(variable, &lookup(variable)?);
            let verdict = verdict(provider, &url);
            (verdict != Verdict::Own).then_some((*variable, url, verdict))
        })
        .collect()
}

pub(crate) fn custom_base_url(provider: &str) -> bool {
    custom_base_url_in(provider, &env)
}

fn custom_base_url_in(provider: &str, lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    let first_party_host = provider == "firstParty"
        && lookup("ANTHROPIC_UNIX_SOCKET").is_none()
        && lookup("ANTHROPIC_BASE_URL").is_some_and(|base| {
            base != "https://api.anthropic.com"
                && Url::parse(&base).is_ok_and(|url| !anthropic_host(&url) && url.host_str().is_some_and(|host| !host.is_empty()))
        });
    provider == "gateway"
        || first_party_host
        || foreign_endpoints_in(provider, lookup).iter().any(|(variable, _, _)| !variable.starts_with("AWS_ENDPOINT_URL"))
}

fn overrides(provider: &str) -> Vec<Override> {
    let mut out = socket();
    match provider {
        "firstParty" => out.extend(first_party()),
        "gateway" => out.extend(gateway()),
        _ => out.extend(foreign_endpoints(provider).into_iter().map(|(variable, url, _)| Override {
            variable: variable.into(),
            env_key: Some(variable.into()),
            value: env(variable).unwrap_or(url),
            pin_variables: vec![variable],
            url_pin: false,
        })),
    }
    out
}

fn custom(over: &Override) -> bool {
    over.variable != "ANTHROPIC_UNIX_SOCKET"
        && !over.env_key.as_deref().is_some_and(|key| key.starts_with("AWS_ENDPOINT_URL"))
        && over.env_key.as_deref() != Some("CLAUDE_CODE_API_BASE_URL")
}

fn route(provider: &'static str) -> Route {
    let overrides = overrides(provider);
    let name = if provider != "gateway" && overrides.iter().any(custom) { "customEndpoint".to_string() } else { list_name(provider).to_string() };
    Route { provider, name, overrides }
}

fn policy() -> Option<Value> {
    crate::config::settings_sources().into_iter().find(|(name, _)| name == "policySettings").map(|(_, value)| value)
}

fn policy_str(key: &str) -> Option<String> {
    policy()?.get(key)?.as_str().map(str::to_string)
}

fn allowed() -> Option<Vec<String>> {
    let list = policy()?.get("allowedProviders")?.as_array()?.clone();
    Some(list.iter().filter_map(Value::as_str).filter(|name| PROVIDER_NAMES.contains(name)).map(str::to_string).collect())
}

fn unrecognized() -> usize {
    let lists: Vec<Value> = crate::managed_settings::all_tiers().into_iter().filter_map(|doc| doc.get("allowedProviders").cloned()).collect();
    let lists = if lists.is_empty() { policy().and_then(|doc| doc.get("allowedProviders").cloned()).into_iter().collect() } else { lists };
    lists
        .iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter(|entry| entry.as_str().is_none_or(|name| !PROVIDER_NAMES.contains(&name)))
        .count()
}

fn pinned(variable: &str) -> Vec<String> {
    let Some(policy) = policy() else { return Vec::new() };
    policy.get("env").and_then(|env| env.get(variable)).and_then(Value::as_str).map(|value| vec![value.trim().to_string()]).unwrap_or_default()
}

fn is_pinned(over: &Override) -> bool {
    over.pin_variables.iter().any(|variable| {
        pinned(variable).iter().any(|pin| if over.url_pin { normalized(pin).is_some() && normalized(pin) == normalized(&over.value) } else { *pin == over.value })
    })
}

fn pin_source() -> &'static str {
    if crate::managed_settings::all_tiers().iter().any(|doc| doc.contains_key("allowedProviders")) {
        "this machine's managed settings (MDM or managed-settings.json: a machine source carries an allowedProviders list, so only its env can pin here)"
    } else {
        "the same managed source that sets the list"
    }
}

struct Origin {
    managed: bool,
    files: Vec<String>,
    shell: bool,
}

fn origin(key: Option<&str>) -> Origin {
    let Some(key) = key else { return Origin { managed: false, files: Vec::new(), shell: false } };
    let sources = crate::config::settings_sources();
    let sets = |name: &str| sources.iter().any(|(source, value)| source == name && value.get("env").and_then(|env| env.get(key)).is_some_and(|value| !value.is_null() && value != "" && value != false));
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut files = Vec::new();
    for source in ["flagSettings", "localSettings", "projectSettings", "userSettings"] {
        if !sets(source) {
            continue;
        }
        let path = match source {
            "localSettings" => Some(crate::config::local_settings_file(&cwd)),
            "projectSettings" => Some(cwd.join(".claude").join("settings.json")),
            "userSettings" => Some(crate::config::config_dir().join("settings.json")),
            _ => None,
        };
        files.push(path.map_or_else(|| "--settings".to_string(), |path| sanitize(&path.display().to_string()).replace(['\t', '\n', '\r'], " ")));
    }
    let managed = sets("policySettings");
    Origin { shell: crate::runtime_env::var_os(key).is_some_and(|value| !value.is_empty()) && !managed && files.is_empty(), managed, files }
}

fn located(origin: &Origin) -> String {
    if origin.managed {
        return " in your organization's managed settings".into();
    }
    let places: Vec<String> = origin.shell.then(|| "your shell environment".to_string()).into_iter().chain(origin.files.iter().map(|file| format!("the \"env\" block of {file}"))).collect();
    if places.is_empty() { String::new() } else { format!(" in {}", places.join(" and ")) }
}

fn removal(origin: &Origin) -> String {
    if origin.files.is_empty() {
        return String::new();
    }
    format!(" (remove it from {}{})", origin.files.join(", "), if origin.shell { " and your shell" } else { "" })
}

fn sanitize(text: &str) -> String {
    crate::policy_helpers::strip_ansi(text)
        .chars()
        .filter(|c| matches!(c, '\t' | '\n') || !(c.is_control() || crate::agent_hooks::is_format_char(*c) || matches!(c, '\u{2028}' | '\u{2029}')))
        .collect()
}

fn host(value: &str) -> String {
    Url::parse(value).ok().and_then(|url| url.host_str().map(|host| match url.port() { Some(port) => format!("{host}:{port}"), None => host.to_string() })).unwrap_or_else(|| "a custom endpoint".into())
}

fn origin_path(value: &str) -> String {
    match Url::parse(value) {
        Ok(url) if !value.is_empty() => sanitize(&format!("{}{}", url.origin().ascii_serialization(), url.path())),
        _ => "a custom endpoint".into(),
    }
}

struct Explained {
    cause: String,
    steps: Vec<String>,
    admin: Vec<String>,
}

pub(crate) fn gateway_required() -> bool {
    gateway_required_by(policy().as_ref())
}

fn gateway_required_by(policy: Option<&Value>) -> bool {
    policy.is_some_and(|policy| {
        policy.get("forceLoginMethod").and_then(Value::as_str) == Some("gateway") || policy.get("forceLoginGatewayUrl").is_some_and(|url| !url.is_null())
    })
}

fn explain(refused: &Refused, allowed: &[String]) -> Explained {
    let Refused { route, reason, over } = refused;
    let provider = route.provider;
    let name = route.name.as_str();
    let over = if name == "customEndpoint" && *reason == Reason::NotListed { route.overrides.iter().find(|over| custom(over)).cloned() } else { over.clone() };
    if over.as_ref().is_some_and(|over| over.variable == "ANTHROPIC_UNIX_SOCKET") {
        return Explained {
            cause: "This session sends every request through a local socket (ANTHROPIC_UNIX_SOCKET) \u{2014} as a `claude ssh` session does, or to a forwarder of your own \u{2014} to a destination this machine cannot verify.".into(),
            steps: vec!["run claude on this machine directly (without ANTHROPIC_UNIX_SOCKET) and sign in here, or ask your administrator.".into()],
            admin: vec!["no allowedProviders entry admits a tunnelled session, because its destination cannot be verified or pinned; machines that must accept `claude ssh` need allowedProviders unset.".into()],
        };
    }
    if let Some(over) = over.as_ref().filter(|_| provider != "firstParty" && provider != "gateway" && (name == "customEndpoint" || *reason == Reason::Endpoint)) {
        return explain_cloud(route, *reason, over, allowed);
    }
    if *reason == Reason::Endpoint && name != "customEndpoint" {
        if let Some(over) = &over {
            let label = provider_label(provider);
            let at = origin(over.env_key.as_deref());
            if over.env_key.is_none() {
                return Explained {
                    cause: format!("This session is signed in to the {label} at {}, which is not the gateway your organization's managed settings name.", host(&over.value)),
                    steps: vec!["run: claude auth logout, then sign in again with /login, or ask your administrator.".into()],
                    admin: vec!["under allowedProviders, a gateway sign-in is admitted only for forceLoginGatewayUrl or an ANTHROPIC_BASE_URL pinned in a managed env block this machine can vouch for (its own administrator sources; the served document only when no machine source sets the list).".into()],
                };
            }
            return Explained {
                cause: format!("This session is set up for {label} with {} pointing at {}{}, which differs from any value your organization's managed settings pin.", over.variable, origin_path(&over.value), located(&at)),
                steps: if at.managed { vec!["ask your administrator.".into()] } else { vec![format!("unset {}{} to use {label}'s own endpoints, then run claude again.", over.variable, removal(&at))] },
                admin: vec![format!("under allowedProviders, {} is honored only when the \"env\" block of {} pins the same value; set it there to sanction this endpoint.", over.variable, pin_source())],
            };
        }
    }
    if name == "anthropic" {
        let choices: Vec<&str> = allowed.iter().filter_map(|name| match name.as_str() {
            "bedrock" => Some("Amazon Bedrock: set CLAUDE_CODE_USE_BEDROCK=1 with AWS credentials (https://code.claude.com/docs/en/amazon-bedrock)"),
            "vertex" => Some("Google Vertex AI: set CLAUDE_CODE_USE_VERTEX=1 with Google Cloud credentials (https://code.claude.com/docs/en/google-vertex-ai)"),
            "foundry" => Some("Microsoft Foundry: set CLAUDE_CODE_USE_FOUNDRY=1 (https://code.claude.com/docs/en/microsoft-foundry)"),
            "anthropicAws" => Some("Claude Platform on AWS: set CLAUDE_CODE_USE_ANTHROPIC_AWS=1 (https://code.claude.com/docs/en/claude-platform-on-aws)"),
            "gateway" => Some("the Cloud gateway: start claude on a machine whose policy requires the gateway sign-in (forceLoginMethod \"gateway\") and sign in with /login"),
            _ => None,
        }).collect();
        let unpinned = route.overrides.iter().find(|over| over.env_key.is_some() && !is_pinned(over));
        let mut admin = vec!["add \"anthropic\" to allowedProviders to permit it.".to_string()];
        if let Some(over) = unpinned {
            admin.push(format!("{} ({}) is also set and not pinned: pin it in the \"env\" block of {} or have it unset, or it is refused next.", over.variable, origin_path(&over.value), pin_source()));
        }
        return Explained {
            cause: "This session would go to the Anthropic API directly (a claude.ai or Console sign-in, or an Anthropic API key).".into(),
            steps: vec![if choices.is_empty() { "ask your administrator.".into() } else { format!("configure an allowed provider \u{2014} {} \u{2014} then run claude again, or ask your administrator.", choices.join("; ")) }],
            admin,
        };
    }
    if name == "customEndpoint" {
        if let Some(over) = &over {
            let place = format!("{}{}", host(&over.value), if over.value.to_ascii_lowercase().starts_with("http:") { " over plain http" } else { "" });
            let unnamed = over.env_key.is_none();
            let at = origin(over.env_key.as_deref());
            let because = if unnamed { format!(" because {} points there", over.variable) } else { format!(" because {} is set{}", over.variable, located(&at)) };
            let direct = !at.managed && allowed.iter().any(|name| name == "anthropic");
            let undo = if unnamed { "remove base_url from that WIF profile".to_string() } else { format!("unset {}{}", over.variable, removal(&at)) };
            let source = pin_source();
            let pin = if unnamed { format!("set ANTHROPIC_BASE_URL to it in the \"env\" block of {source} (it outranks a profile's base_url)") } else { format!("pin {} in the \"env\" block of {source}", over.variable) };
            if *reason == Reason::Endpoint {
                return Explained {
                    cause: format!("This session sends requests to {}{because}, which differs from the value your organization's managed settings pin (or that pin comes from a source this session cannot vouch for yet).", origin_path(&over.value)),
                    steps: vec![if direct { format!("{undo} to use the Anthropic API directly, then run claude again, or ask your administrator.") } else { "ask your administrator.".into() }],
                    admin: vec![format!("allowedProviders lists \"customEndpoint\", but this endpoint is not pinned: {pin} so only your endpoint is admitted.")],
                };
            }
            return Explained {
                cause: format!("This session sends requests to {place}{because}."),
                steps: vec![if direct { format!("{undo} to use the Anthropic API directly, then run claude again.") } else { "ask your administrator.".into() }],
                admin: vec![if at.managed {
                    format!("managed settings set {} but allowedProviders does not list \"customEndpoint\"; add it or remove the env entry.", over.variable)
                } else {
                    format!("to sanction this endpoint, add \"customEndpoint\" to allowedProviders and {pin}.")
                }],
            };
        }
    }
    if name == "gateway" {
        let gateway = label("gateway");
        if gateway_required() {
            return Explained {
                cause: format!("This session is set up for the {gateway} because managed settings on this machine require the gateway sign-in (forceLoginMethod \"gateway\" / forceLoginGatewayUrl)."),
                steps: vec!["ask your administrator \u{2014} this policy cannot be satisfied from here.".into()],
                admin: vec!["managed settings require the Cloud gateway sign-in but allowedProviders does not list \"gateway\"; add it or remove the gateway requirement.".into()],
            };
        }
        return Explained {
            cause: format!("This session is set up for a {gateway} because CLAUDE_CODE_USE_GATEWAY is set with ANTHROPIC_BASE_URL and ANTHROPIC_AUTH_TOKEN."),
            steps: vec!["unset CLAUDE_CODE_USE_GATEWAY, then run claude again.".into()],
            admin: vec!["add \"gateway\" to allowedProviders to permit it.".into()],
        };
    }
    let variable = selector(provider);
    if provider == "firstParty" || variable.is_empty() {
        return Explained {
            cause: format!("This session is set up for {}.", provider_label(provider)),
            steps: vec!["ask your administrator.".into()],
            admin: vec![format!("add \"{name}\" to allowedProviders to permit it.")],
        };
    }
    let provider_name = label(provider);
    let at = origin(Some(variable));
    Explained {
        cause: format!("This session is set up for {provider_name} because {variable} is set{}.", located(&at)),
        steps: if at.managed { vec!["ask your administrator \u{2014} nothing on this machine can change it.".into()] } else { vec![format!("unset {variable}{}, then run claude again.", removal(&at))] },
        admin: if at.managed {
            vec![format!("managed settings select {provider_name} (env.{variable}) but allowedProviders does not list \"{name}\"; add it or remove the env entry.")]
        } else {
            vec![format!("add \"{name}\" to allowedProviders to permit it.")]
        },
    }
}

fn explain_cloud(route: &Route, reason: Reason, over: &Override, allowed: &[String]) -> Explained {
    let provider = route.provider;
    let label = provider_label(provider);
    let variable = over.variable.as_str();
    let found = foreign_endpoints(provider).into_iter().find(|(name, _, _)| *name == variable);
    let url = found.as_ref().map_or_else(|| over.value.clone(), |(_, url, _)| url.clone());
    let verdict = found.map_or(Verdict::Foreign, |(_, _, verdict)| verdict);
    let at = origin(over.env_key.as_deref());
    let set = located(&at);
    let cause = match verdict {
        Verdict::Unparsable => format!("{variable} is set{set} to a value that is not a URL, so where this session's {label} requests would go cannot be told."),
        Verdict::Insecure => format!("This session sends its {label} requests to {} over plain http because {variable} is set{set}; {label} is only reached over https.", host(&url)),
        _ if variable.starts_with("AWS_ENDPOINT_URL") => format!("{variable} is set{set} and points the AWS SDK's {label} clients at {}; that is not one of {label}'s own service hosts.", host(&url)),
        _ if variable == "ANTHROPIC_FOUNDRY_RESOURCE" => format!("ANTHROPIC_FOUNDRY_RESOURCE is set{set} to a value that makes the {label} endpoint {}; that is not one of {label}'s own service hosts.", host(&url)),
        _ => format!("This session sends its {label} requests to {} because {variable} is set{set}; that is not one of {label}'s own service hosts.", host(&url)),
    };
    let fixable = !at.managed && allowed.iter().any(|name| name == list_name(provider));
    let fix = if variable == "ANTHROPIC_FOUNDRY_RESOURCE" {
        "set ANTHROPIC_FOUNDRY_RESOURCE to the bare resource name (such as my-resource), not a URL or host, then run claude again.".to_string()
    } else if variable == "ANTHROPIC_FOUNDRY_BASE_URL" && env("ANTHROPIC_FOUNDRY_RESOURCE").is_none() {
        format!("replace ANTHROPIC_FOUNDRY_BASE_URL{} with ANTHROPIC_FOUNDRY_RESOURCE set to your Foundry resource name, then run claude again.", removal(&at))
    } else {
        format!("unset {variable}{} to use {label}'s own endpoint, then run claude again.", removal(&at))
    };
    let steps = vec![if fixable { fix } else { "ask your administrator.".into() }];
    let pin = format!("pin {variable} to it in the \"env\" block of {}", pin_source());
    if reason == Reason::Endpoint {
        return Explained {
            cause: format!("{cause} It differs from the value your organization's managed settings pin (or that pin comes from a source this session cannot vouch for yet)."),
            steps,
            admin: vec![if route.name == "customEndpoint" {
                format!("allowedProviders lists \"customEndpoint\", but this endpoint is not pinned: {pin} so only your endpoint is admitted.")
            } else {
                format!("under allowedProviders, {variable} is honored only when pinned: {pin}, or have it unset.")
            }],
        };
    }
    Explained {
        cause,
        steps,
        admin: vec![if at.managed {
            format!("managed settings set {variable} but allowedProviders does not list \"customEndpoint\"; add it (the managed value is then the pin) or correct the env entry.")
        } else {
            format!("under allowedProviders, {variable} may only name {label}'s own service over https unless \"customEndpoint\" is listed and the endpoint is pinned; to sanction it, add \"customEndpoint\" and {pin}.")
        }],
    }
}

fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

fn message(refused: &[Refused], allowed: &[String]) -> String {
    let count = unrecognized();
    let ignored: Vec<String> = (count > 0)
        .then(|| {
            let file = crate::managed_settings::all_tiers().iter().any(|doc| doc.contains_key("allowedProviders")).then(|| crate::config::managed_settings_path().display().to_string());
            format!(
                "Admins: {count} allowedProviders {}{} {} not a known provider name and {} ignored; known names: {}.",
                if count == 1 { "entry" } else { "entries" },
                file.map(|file| format!(" in {file}")).unwrap_or_default(),
                if count == 1 { "is" } else { "are" },
                if count == 1 { "was" } else { "were" },
                PROVIDER_NAMES.join(", "),
            )
        })
        .into_iter()
        .collect();
    let explained: Vec<Explained> = refused.iter().map(|refused| explain(refused, allowed)).collect();
    let causes = explained.iter().map(|explained| explained.cause.as_str()).collect::<Vec<_>>().join(" ");
    let mut lines = if allowed.is_empty() {
        vec![
            format!(
                "Your organization's managed settings allow Claude Code to use no API provider at all (allowedProviders {}), so it cannot start on this machine.",
                if count > 0 { "lists only unrecognized entries" } else { "is an empty list" }
            ),
            causes,
            String::new(),
            "To continue: ask your administrator to list at least one provider in allowedProviders.".into(),
        ]
    } else {
        let steps = dedupe(explained.iter().flat_map(|explained| explained.steps.clone()));
        let admin = dedupe(explained.iter().flat_map(|explained| explained.admin.clone()));
        let mut lines = vec![
            format!("Your organization's managed settings allow Claude Code to use: {}.", allowed.iter().map(|name| admitted_label(name)).collect::<Vec<_>>().join(", ")),
            causes,
            String::new(),
            format!("To continue: {}", steps.join(" Or: ")),
        ];
        lines.extend(admin.into_iter().map(|line| format!("Admins: {line}")));
        lines
    };
    lines.extend(ignored);
    lines.join("\n")
}

fn secondary(provider: &str) -> Option<&'static str> {
    (provider == "bedrock" && truthy("CLAUDE_CODE_USE_MANTLE")).then_some("mantle")
}

fn refusal() -> Option<String> {
    let allowed = allowed()?;
    let provider = crate::tips::provider();
    let mut routes = vec![route(provider)];
    if let Some(other) = secondary(provider).filter(|other| *other != provider) {
        routes.push(route(other));
    }
    let refused: Vec<Refused> = routes
        .into_iter()
        .filter_map(|route| {
            if !allowed.contains(&route.name) {
                let over = route.overrides.first().cloned();
                return Some(Refused { route, reason: Reason::NotListed, over });
            }
            let over = route.overrides.iter().find(|over| !is_pinned(over)).cloned()?;
            Some(Refused { route, reason: Reason::Endpoint, over: Some(over) })
        })
        .collect();
    (!refused.is_empty()).then(|| message(&refused, &allowed))
}

const UNREADABLE: &str = "Unable to read managed policy settings, which may restrict the API providers this machine may use (allowedProviders). Contact your administrator.";

pub(crate) fn route_refusal() -> Option<String> {
    if crate::managed_settings::models_held_closed() {
        return Some(UNREADABLE.into());
    }
    refusal()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forced_gateway_sign_in_is_read_from_the_managed_settings() {
        assert!(gateway_required_by(Some(&serde_json::json!({"forceLoginMethod": "gateway"}))));
        assert!(gateway_required_by(Some(&serde_json::json!({"forceLoginGatewayUrl": "https://gw.example"}))));
        assert!(!gateway_required_by(Some(&serde_json::json!({"forceLoginMethod": "console", "forceLoginGatewayUrl": null}))));
        assert!(!gateway_required_by(None));
    }

    #[test]
    fn cloud_hosts_are_told_from_foreign_ones() {
        assert!(verdict("bedrock", "https://bedrock-runtime.us-east-1.amazonaws.com") == Verdict::Own);
        assert!(verdict("bedrock", "http://bedrock-runtime.us-east-1.amazonaws.com") == Verdict::Insecure);
        assert!(verdict("bedrock", "https://proxy.example.com") == Verdict::Foreign);
        assert!(verdict("vertex", "https://us-east5-aiplatform.googleapis.com") == Verdict::Own);
        assert!(verdict("foundry", "https://my-resource.services.ai.azure.com") == Verdict::Own);
        assert!(verdict("foundry", "not a url") == Verdict::Unparsable);
    }

    #[test]
    fn an_empty_list_says_nothing_may_start() {
        let route = Route { provider: "firstParty", name: "anthropic".into(), overrides: Vec::new() };
        let text = message(&[Refused { route, reason: Reason::NotListed, over: None }], &[]);
        assert!(text.starts_with("Your organization's managed settings allow Claude Code to use no API provider at all (allowedProviders "));
        assert!(text.contains("\nThis session would go to the Anthropic API directly (a claude.ai or Console sign-in, or an Anthropic API key).\n\nTo continue: ask your administrator to list at least one provider in allowedProviders."));
    }

    #[test]
    fn a_base_url_of_the_users_own_is_told_from_the_providers() {
        let with = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
        };
        assert!(!custom_base_url_in("firstParty", &with(&[])));
        assert!(!custom_base_url_in("firstParty", &with(&[("ANTHROPIC_BASE_URL", "https://api.anthropic.com")])));
        assert!(!custom_base_url_in("firstParty", &with(&[("ANTHROPIC_BASE_URL", "http://api.anthropic.com/v1")])));
        assert!(custom_base_url_in("firstParty", &with(&[("ANTHROPIC_BASE_URL", "https://llm.corp.example")])));
        assert!(!custom_base_url_in("firstParty", &with(&[("ANTHROPIC_BASE_URL", "https://llm.corp.example"), ("ANTHROPIC_UNIX_SOCKET", "/tmp/s")])));
        assert!(custom_base_url_in("gateway", &with(&[])));
        assert!(custom_base_url_in("bedrock", &with(&[("ANTHROPIC_BEDROCK_BASE_URL", "https://proxy.corp.example")])));
        assert!(!custom_base_url_in("bedrock", &with(&[("ANTHROPIC_BEDROCK_BASE_URL", "https://bedrock-runtime.us-east-1.amazonaws.com")])));
        assert!(!custom_base_url_in("bedrock", &with(&[("AWS_ENDPOINT_URL", "https://proxy.corp.example")])));
        assert!(custom_base_url_in("foundry", &with(&[("ANTHROPIC_FOUNDRY_BASE_URL", "https://proxy.corp.example")])));
    }
}
