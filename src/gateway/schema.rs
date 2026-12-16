use std::collections::HashSet;

use indexmap::IndexMap;
use regex::Regex;

use super::js::Js;
use super::net;
use super::pem;
use super::zod::{self, array, array_worded, boolean, coerced, custom, custom_at, discriminated, key, literal, num, object, one_of, record, record_keyed, strict, string, union, unknown, Schema, Wording};

const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

const MODELS_WORDING: &str = "models on an upstream needs at least one entry: the only models to send to this upstream, named as clients send them, for example models: [claude-opus-4-8]. Remove the key to send it every model.";

const GROUPS_WORDING: &str = "groups on an upstream must be a list of IdP group names, none empty, for example groups: [team-a]. Only developers in one of them are sent to this upstream. Remove the key to serve everyone.";

const MANTLE_MODELS_WORDING: &str = "a mantle upstream needs a models list: the models your AWS account has on Mantle, named as clients send them, for example models: [claude-opus-4-7, claude-haiku-4-5]. Only these go to this upstream.";

const METADATA_BASE_URL: &str = "base_url targets a metadata endpoint";

const LOGIN_NOTICE_MAX: usize = 500;

const INPUT_TAGGING: &[&str] = &["last_message", "user_messages", "all_messages", "all_messages_and_system"];

fn pattern(source: &str) -> impl Fn(&str) -> bool + 'static {
    let compiled = Regex::new(source).expect("gateway schema pattern");
    move |text| compiled.is_match(text)
}

fn text_of(value: &Js) -> &str {
    value.as_str().unwrap_or("")
}

fn obj(value: &Js) -> IndexMap<String, Js> {
    value.as_obj().cloned().unwrap_or_default()
}

const RESERVED_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "host",
    "content-length",
    "content-encoding",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "expect",
    "content-type",
    "accept",
    "accept-encoding",
    "user-agent",
    "x-litellm-end-user-id",
];

const RESERVED_PREFIXES: &[&str] = &["anthropic-", "x-stainless-", "x-claude-gateway-", "x-goog-", "x-amz-", "x-amzn-"];

fn reserved_header(lower: &str) -> bool {
    RESERVED_HEADERS.contains(&lower) || RESERVED_PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
}

fn headers() -> Schema {
    let token = pattern(r"^[!#$%&'*+.^_`|~0-9A-Za-z-]+$");
    let printable = pattern(r"^[\x20-\x7e]+$");
    record(string())
        .super_refine(move |value, ctx| {
            let mut seen = HashSet::new();
            for (name, entry) in obj(value) {
                let lower = name.to_lowercase();
                let entry = text_of(&entry);
                let problem = if !token(&name) {
                    Some("is not a valid HTTP header name")
                } else if seen.contains(&lower) {
                    Some("is listed twice (header names ignore case)")
                } else if reserved_header(&lower) {
                    Some("is reserved (the gateway or the provider's SDK sets or signs it). Remove it from this upstream's headers.")
                } else if !printable(entry) || entry != zod::js_trim(entry) {
                    Some("has an empty or invalid value: use printable ASCII with no space at either end (if it comes from a ${VAR}, check that variable's value)")
                } else {
                    None
                };
                seen.insert(lower);
                if let Some(problem) = problem {
                    ctx.add(custom_at(vec![key(&name)], format!("header '{name}' {problem}")));
                }
            }
        })
        .optional()
}

fn upstream_models() -> Schema {
    array_worded(string().min(1), Wording { required: None, invalid: Some(MODELS_WORDING) }).min_msg(1, MODELS_WORDING).optional()
}

fn upstream_groups() -> Schema {
    array_worded(string().min_msg(1, GROUPS_WORDING), Wording { required: None, invalid: Some(GROUPS_WORDING) }).min_msg(1, GROUPS_WORDING).optional()
}

fn header_value() -> Schema {
    string().min(1).regex(pattern(r"^[\x21-\x7e]+$"), "must be a valid header value")
}

fn assume_role() -> Schema {
    strict(vec![
        (
            "role_arn",
            string().regex(
                pattern(r"^arn:aws(-us-gov)?:iam::[0-9]{12}:role/[A-Za-z0-9_+=,.@/-]+$"),
                "must be an IAM role ARN (arn:aws:iam::<account>:role/<name>)",
            ),
        ),
        (
            "external_id",
            string().regex(pattern(r"^[A-Za-z0-9_+=,.@:/-]{2,1224}$"), "must be 2 to 1224 characters of letters, digits and _+=,.@:/-").optional(),
        ),
        ("session_name", one_of(&["email", "sub"]).optional()),
    ])
    .optional()
}

fn optional_base_url() -> Schema {
    string().optional().refine(|value| value.is_undefined() || net::safe_url(text_of(value)), METADATA_BASE_URL)
}

fn optional_min1() -> Schema {
    string().min(1).optional()
}

fn aws_auth(fields: Vec<(&'static str, Schema)>) -> Schema {
    strict(fields)
        .default(Js::Obj(IndexMap::new()))
        .refine(
            |value| value.get("aws_access_key_id").truthy() == value.get("aws_secret_access_key").truthy(),
            "aws_access_key_id and aws_secret_access_key must be set together",
        )
        .refine(
            |value| !value.get("aws_session_token").truthy() || value.get("aws_access_key_id").truthy(),
            "aws_session_token requires aws_access_key_id and aws_secret_access_key",
        )
}

fn sigv4_auth() -> Schema {
    aws_auth(vec![
        ("aws_access_key_id", optional_min1()),
        ("aws_secret_access_key", optional_min1()),
        ("aws_session_token", optional_min1()),
        ("aws_bearer_token", optional_min1()),
    ])
}

fn aws_region() -> Schema {
    string().regex(pattern(r"^[a-z0-9-]+$"), "must be an AWS region (lowercase alnum + hyphens)")
}

fn gcp_id(message: &str) -> Schema {
    string().regex(pattern(r"^[A-Za-z0-9_-]+$"), message)
}

fn upstream(provider: &str, fields: Vec<(&'static str, Schema)>) -> Schema {
    let mut shape = vec![("name", string().optional()), ("headers", headers()), ("groups", upstream_groups())];
    let mut fields = fields.into_iter();
    // `models` sits before `provider` on every option but mantle's.
    if provider != "mantle" {
        shape.push(("models", upstream_models()));
    }
    shape.push(("provider", literal(Js::Str(provider.into()))));
    shape.extend(fields.by_ref());
    strict(shape)
}

fn upstream_entry() -> Schema {
    discriminated(
        "provider",
        vec![
            upstream(
                "anthropic",
                vec![
                    ("base_url", string().default(Js::Str(ANTHROPIC_BASE_URL.into())).refine(|value| net::safe_url(text_of(value)), METADATA_BASE_URL)),
                    (
                        "auth",
                        union(vec![
                            object(vec![("api_key", string().min(1))]).strict(),
                            object(vec![("oauth_token", string().min(1))]).strict(),
                            object(vec![
                                ("federation_rule_id", string().min(1)),
                                ("organization_id", string().min(1)),
                                ("identity_token_file", string().min(1)),
                                ("service_account_id", string().optional()),
                                ("workspace_id", string().optional()),
                            ])
                            .strict(),
                        ]),
                    ),
                    ("forward_user_identity", boolean().optional()),
                ],
            ),
            upstream(
                "bedrock",
                vec![
                    ("region", string().min(1)),
                    (
                        "guardrail",
                        strict(vec![("id", header_value()), ("version", header_value()), ("input_tagging", one_of(INPUT_TAGGING).optional())]).optional(),
                    ),
                    ("guardrail_trace", boolean().optional()),
                    ("base_url", optional_base_url()),
                    ("auth", sigv4_auth()),
                    ("assume_role", assume_role()),
                ],
            ),
            upstream(
                "mantle",
                vec![
                    ("region", aws_region()),
                    ("base_url", optional_base_url()),
                    (
                        "models",
                        array_worded(string().min(1), Wording { required: Some(MANTLE_MODELS_WORDING), invalid: Some(MANTLE_MODELS_WORDING) }).min_msg(
                            1,
                            "a mantle upstream needs at least one entry in models: list the models your AWS account has on Mantle, named as clients send them.",
                        ),
                    ),
                    ("auth", sigv4_auth()),
                    ("assume_role", assume_role()),
                ],
            ),
            upstream(
                "anthropicAws",
                vec![
                    ("region", aws_region()),
                    ("workspace_id", header_value()),
                    ("base_url", optional_base_url()),
                    (
                        "auth",
                        aws_auth(vec![
                            ("api_key", optional_min1()),
                            ("aws_access_key_id", optional_min1()),
                            ("aws_secret_access_key", optional_min1()),
                            ("aws_session_token", optional_min1()),
                        ]),
                    ),
                ],
            ),
            upstream(
                "anthropicGoogleCloud",
                vec![
                    ("project_id", gcp_id("must be a GCP project id")),
                    ("workspace_id", gcp_id("must be a workspace id")),
                    ("location", gcp_id("must be a GCP location").default(Js::Str("global".into()))),
                    ("base_url", optional_base_url()),
                    (
                        "auth",
                        strict(vec![("service_account_json", optional_min1()), ("access_token", optional_min1())]).default(Js::Obj(IndexMap::new())),
                    ),
                ],
            ),
            upstream(
                "vertex",
                vec![
                    ("region", string().min(1)),
                    ("project_id", string().min(1)),
                    ("base_url", optional_base_url()),
                    (
                        "auth",
                        strict(vec![("service_account_json", string().optional()), ("access_token", string().optional())]).default(Js::Obj(IndexMap::new())),
                    ),
                ],
            ),
            upstream(
                "foundry",
                vec![
                    (
                        "resource",
                        string().regex(
                            pattern(r"(?i)^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])$"),
                            "must be 2-64 letters, digits or hyphens, not starting or ending with a hyphen",
                        ),
                    ),
                    ("base_url", optional_base_url()),
                    ("auth", union(vec![strict(vec![("api_key", string().min(1))]), strict(vec![("use_azure_ad", literal(Js::Bool(true)))])])),
                ],
            ),
        ],
    )
}

fn cidr() -> Schema {
    string().refine(|value| net::cidr_ok(text_of(value)), "must be a valid IP or CIDR")
}

fn loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn listen() -> Schema {
    strict(vec![
        ("host", string().default(Js::Str("0.0.0.0".into()))),
        ("port", coerced().default(Js::Num(8080.0))),
        ("tls", strict(vec![("cert", string()), ("key", string())]).optional()),
        ("public_url", string().url().map(|value| Js::Str(text_of(&value).strip_suffix('/').unwrap_or(text_of(&value)).to_string())).optional()),
        ("trusted_proxies", array(cidr()).default(Js::Arr(Vec::new()))),
    ])
    .refine_at(
        |value| !value.get("public_url").is_undefined() || loopback_host(text_of(value.get("host"))),
        &["public_url"],
        "listen.public_url is required when listen.host is not a loopback address \u{2014} set it to the externally-visible origin (e.g. https://claude-gateway.corp.example.com). Without it the IdP redirect_uri and token issuer would be derived from the client-controlled Host header.",
    )
}

fn positive_int() -> Schema {
    coerced().int().positive()
}

fn empty() -> Js {
    Js::Obj(IndexMap::new())
}

fn rate(max: f64) -> Schema {
    strict(vec![("max", positive_int().default(Js::Num(max))), ("window_seconds", positive_int().default(Js::Num(600.0)))]).default(empty())
}

fn upstream_rules(value: &Js, ctx: &mut zod::Adder) {
    let upstreams = value.as_arr().cloned().unwrap_or_default();
    let mut names = HashSet::new();
    for upstream in &upstreams {
        let name = upstream.get("name").key_string();
        if names.contains(&name) {
            ctx.add(custom(format!("duplicate upstream name '{name}' \u{2014} set distinct 'name:' on each")));
        }
        names.insert(name.clone());
        let provider = text_of(upstream.get("provider"));
        if matches!(provider, "bedrock" | "mantle") && upstream.get("assume_role").truthy() && upstream.get("auth").get("aws_bearer_token").truthy() {
            ctx.add(custom(format!(
                "upstream '{name}': assume_role needs SigV4 source credentials (access keys or the ambient AWS chain, auth: {{}}); aws_bearer_token cannot call sts:AssumeRole"
            )));
        }
        let host = if provider == "anthropic" && upstream.get("forward_user_identity").truthy() {
            reqwest::Url::parse(text_of(upstream.get("base_url")))
                .ok()
                .map(|url| url.host_str().unwrap_or("").strip_suffix('.').map(str::to_string).unwrap_or_else(|| url.host_str().unwrap_or("").to_string()))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let aws_external = pattern(r"^aws-external-anthropic\.[^.]+\.api\.aws$");
        if host == "anthropic.com" || host.ends_with(".anthropic.com") || aws_external(&host) || host == "claude.googleapis.com" {
            ctx.add(custom(format!(
                "upstream '{name}': forward_user_identity is for identifying users to a proxy you run at base_url; it is refused for {host} so user emails are never sent to Anthropic"
            )));
        }
    }
    let bedrock: Vec<&Js> = upstreams.iter().filter(|upstream| upstream.get("provider").as_str() == Some("bedrock")).collect();
    let guarded = |upstream: &&Js| upstream.get("guardrail").truthy();
    if bedrock.iter().any(guarded) && !bedrock.iter().all(guarded) {
        ctx.add(custom("set guardrail: on all bedrock upstreams or none \u{2014} failover could otherwise send requests to a bedrock upstream without the guardrail"));
    }
    let tagging: HashSet<String> = bedrock.iter().map(|upstream| upstream.get("guardrail").get("input_tagging").to_json()).collect();
    if tagging.len() > 1 {
        ctx.add(custom("set the same guardrail.input_tagging on all bedrock upstreams \u{2014} failover could otherwise send requests to a bedrock upstream that tags them differently"));
    }
    if bedrock.iter().any(guarded) && upstreams.iter().any(|upstream| upstream.get("provider").as_str() == Some("mantle")) {
        ctx.add(custom("a mantle upstream cannot be used beside a bedrock upstream that has a guardrail, because the gateway applies no guardrail to requests it sends to Mantle. Remove every mantle upstream, or remove the guardrail from every bedrock upstream."));
    }
}

pub fn groups_jsonpath(path: &str) -> bool {
    static STEP: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r"\.[A-Za-z_][A-Za-z0-9_]*|\['[^'\\\x00-\x1f]+'\]|\[\*\]|\[\?@\.[A-Za-z_][A-Za-z0-9_]* ?== ?'[^'\\\x00-\x1f]*'\]",
        )
        .unwrap()
    });
    let rest = path.char_indices().nth(1).map_or("", |(at, _)| &path[at..]);
    (path.starts_with("$.") || path.starts_with("$['")) && STEP.replace_all(rest, "").is_empty()
}

pub fn plain_text(text: &str) -> String {
    static ESCAPES: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\x1b\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\x1b[\]PX^_][^\x1b\x07]*(?:\x07|\x1b\\)").unwrap());
    static CONTROLS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\u{2028}\u{2029}]+").unwrap());
    static SPACES: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| Regex::new(r" {2,}").unwrap());
    let mut out = text.to_string();
    for _ in 0..4 {
        let next = ESCAPES.replace_all(&out, "").into_owned();
        if next == out {
            break;
        }
        out = next;
    }
    let spaced = CONTROLS.replace_all(&out, " ");
    zod::js_trim(&SPACES.replace_all(&spaced, " ")).to_string()
}

fn uri_component_len(text: &str) -> usize {
    text.chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_.!~*'()".contains(c) { 1 } else { 3 * c.len_utf8() })
        .sum()
}

pub fn label_problem(name: &str, value: &str) -> Option<String> {
    let name_ok = !name.is_empty() && name.len() <= 255 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !name_ok {
        return Some(format!("label name '{name}' may use only letters, digits, \".\", \"_\" and \"-\", 255 characters at most"));
    }
    let lower = name.to_lowercase();
    const RESERVED: &[&str] = &["service.name", "service.version", "claude.deployment_mode", "host.arch", "os.type", "os.version", "wsl.version"];
    if RESERVED.contains(&lower.as_str()) || ["enduser.", "user.", "identity."].iter().any(|prefix| lower.starts_with(prefix)) {
        return Some(format!("label '{name}' is reserved: the gateway or Claude sets it. Use another name"));
    }
    if value.is_empty() || value.chars().any(|c| !('\x21'..='\x7e').contains(&c) || ",;=\\\"%".contains(c)) {
        return Some(format!(
            "label '{name}' needs a non-empty value of printable ASCII with no space and none of , ; = \\ \" % (if it comes from a ${{VAR}}, check that variable's value)"
        ));
    }
    if uri_component_len(value) > 255 {
        return Some(format!("label '{name}' has too long a value: the limit is 255 characters, and characters such as / : @ count as three"));
    }
    None
}

pub fn google_auth_problems(url: &str, headers: &Js) -> Vec<String> {
    let Ok(parsed) = reqwest::Url::parse(url) else { return vec!["auth.google needs a url that parses".into()] };
    let host = parsed.host_str().unwrap_or("");
    let host = host.strip_suffix('.').unwrap_or(host);
    let mut out = Vec::new();
    if parsed.scheme() != "https" {
        out.push("auth.google needs an https:// url: over http:// the access token would cross the network unencrypted".into());
    }
    if !(host == "googleapis.com" || (host.ends_with(".googleapis.com") && !host.split('.').any(str::is_empty))) {
        out.push(format!("auth.google sends a Google access token, so url must be a googleapis.com host such as https://telemetry.googleapis.com (got {host})"));
    }
    if obj(headers).keys().any(|name| name.to_lowercase() == "authorization") {
        out.push("auth.google sets the Authorization header on each export: remove Authorization from headers, or remove auth".into());
    }
    out
}

fn price_identity(model: &str) -> String {
    match crate::model_catalog::by_provider_id(model) {
        Some(entry) => format!("builtin:{}", crate::model::canonical(entry.first_party)),
        None => format!("string:{}", model.to_lowercase()),
    }
}

pub fn same_priced_model(left: &str, right: &str) -> bool {
    price_identity(left) == price_identity(right)
}

fn client_auth_rules(value: &Js, ctx: &mut zod::Adder) {
    let at = |segments: &[&str]| segments.iter().map(|segment| key(segment)).collect::<Vec<_>>();
    let secret = !value.get("client_secret").is_undefined();
    let assertion = value.get("client_assertion");
    if value.get("token_endpoint_auth_method").as_str() != Some("private_key_jwt") {
        if !secret {
            ctx.add(custom_at(at(&["client_secret"]), "oidc.client_secret is required \u{2014} or, if your IdP issues certificates instead of secrets (for example Microsoft Entra certificate credentials), set token_endpoint_auth_method: private_key_jwt with a client_assertion block"));
        }
        if !assertion.is_undefined() {
            ctx.add(custom_at(at(&["client_assertion"]), "oidc.client_assertion is only used with token_endpoint_auth_method: private_key_jwt \u{2014} set that and remove client_secret, or remove this block"));
        }
        return;
    }
    if secret {
        ctx.add(custom_at(at(&["client_secret"]), "oidc.client_secret must be removed when token_endpoint_auth_method is private_key_jwt \u{2014} the gateway authenticates to the IdP with the client_assertion certificate instead"));
    }
    if assertion.is_undefined() {
        ctx.add(custom_at(at(&["client_assertion"]), "oidc.client_assertion is required when token_endpoint_auth_method is private_key_jwt: private_key_pem (the key the gateway signs with) and certificate_pem (the certificate you uploaded to the IdP)"));
        return;
    }
    let key_pem = text_of(assertion.get("private_key_pem"));
    let certificate_pem = text_of(assertion.get("certificate_pem"));
    let key_path = || at(&["client_assertion", "private_key_pem"]);
    let certificate_path = || at(&["client_assertion", "certificate_pem"]);
    if key_pem.contains("ENCRYPTED") {
        ctx.add(custom_at(key_path(), "oidc.client_assertion.private_key_pem is encrypted with a passphrase; the gateway needs the key as an unencrypted PEM file"));
        return;
    }
    let Some(private_key) = pem::private_key(key_pem) else {
        ctx.add(custom_at(key_path(), "oidc.client_assertion.private_key_pem is not a PEM private key the gateway can read \u{2014} expected a key beginning with \"-----BEGIN PRIVATE KEY-----\" (PKCS#8) or \"-----BEGIN RSA PRIVATE KEY-----\" (PKCS#1)"));
        return;
    };
    if private_key.kind != "rsa" {
        ctx.add(custom_at(key_path(), format!("oidc.client_assertion.private_key_pem must be an RSA key (the client assertion is signed with RS256); got {}", private_key.kind)));
        return;
    }
    let bits = private_key.rsa.as_ref().map_or(0, pem::RsaPublic::bits);
    if bits < 2048 {
        ctx.add(custom_at(key_path(), format!("oidc.client_assertion.private_key_pem must be an RSA key of at least 2048 bits; got {bits}")));
        return;
    }
    if certificate_pem.split("-----BEGIN CERTIFICATE-----").count() > 2 {
        ctx.add(custom_at(certificate_path(), "oidc.client_assertion.certificate_pem must contain only the client certificate, not a chain \u{2014} keep the one certificate issued for private_key_pem (with openssl pkcs12, add -clcerts)"));
        return;
    }
    let Some(certificate_key) = pem::certificate(certificate_pem) else {
        ctx.add(custom_at(certificate_path(), "oidc.client_assertion.certificate_pem is not a PEM certificate the gateway can read \u{2014} expected one beginning with \"-----BEGIN CERTIFICATE-----\""));
        return;
    };
    if certificate_key.as_ref() != private_key.rsa.as_ref() {
        ctx.add(custom_at(certificate_path(), "oidc.client_assertion.certificate_pem does not match private_key_pem \u{2014} use the certificate that was issued for this key"));
    }
}

const MANAGED_AUTH_PARAMS: &[&str] = &["redirect_uri", "state", "nonce", "code_challenge", "code_challenge_method", "scope", "response_type", "response_mode", "client_id"];

fn oidc() -> Schema {
    let csp_free = pattern(r#"[;,'"\s]"#);
    strict(vec![
        ("issuer", string().refine(|value| net::safe_url(text_of(value)), "oidc.issuer must be an http(s) URL and not target a cloud metadata endpoint")),
        ("client_id", string().min(1)),
        ("client_secret", optional_min1()),
        ("client_assertion", strict(vec![("private_key_pem", string().min(1)), ("certificate_pem", string().min(1))]).optional()),
        ("ca_cert_pem", string().optional()),
        ("groups_claim", string().min(1).default(Js::Str("groups".into()))),
        (
            "groups_jsonpath",
            string()
                .refine_with(
                    |value| groups_jsonpath(text_of(value)),
                    |value| format!(
                        "oidc.groups_jsonpath {} is not a JSONPath that the gateway reads: after $ it takes only .name (letters, digits and _, not starting with a digit), ['any other name'], [*] and [?@.field=='value'], and it must start with .name or ['name']. For a plain claim name or a JSON Pointer, use oidc.groups_claim",
                        value.to_json()
                    ),
                )
                .optional(),
        ),
        ("email_claim", union(vec![string().min(1), array(string().min(1)).min(1)]).default(Js::Str("email".into()))),
        ("user_id_claim", optional_min1()),
        ("userinfo_fallback", boolean().default(Js::Bool(false))),
        ("use_pkce", boolean().default(Js::Bool(true))),
        ("clock_skew_seconds", coerced().int().nonnegative().optional()),
        ("token_endpoint_auth_method", one_of(&["client_secret_basic", "client_secret_post", "private_key_jwt"]).optional()),
        ("id_token_signed_response_alg", one_of(&["RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "ES512", "EdDSA"]).optional()),
        ("additional_authorized_parties", array(string()).optional()),
        (
            "discovery_url",
            string()
                .url()
                .refine(|value| net::safe_url(text_of(value)), "oidc.discovery_url must be an http(s) URL and not target a cloud metadata endpoint")
                .refine(
                    |value| reqwest::Url::parse(text_of(value)).is_ok_and(|url| url.path().contains("/.well-known/")),
                    "oidc.discovery_url must point at the discovery document itself (path containing /.well-known/) \u{2014} openid-client appends /.well-known/openid-configuration to any other path",
                )
                .optional(),
        ),
        ("use_proxy", boolean().optional()),
        (
            "scopes",
            array(string().trim().min(1).refine(|value| !text_of(value).chars().any(char::is_whitespace), "must be a single OAuth scope token (no whitespace)"))
                .optional()
                .refine(
                    |value| value.is_undefined() || value.as_arr().is_some_and(|scopes| scopes.iter().any(|scope| scope.as_str() == Some("openid"))),
                    "oidc.scopes must include 'openid' \u{2014} without it the IdP will not return an id_token",
                ),
        ),
        ("scope_on_refresh", boolean().default(Js::Bool(false))),
        (
            "extra_auth_params",
            record_keyed(string().min(1), string()).default(empty()).refine(
                |value| !obj(value).keys().any(|name| MANAGED_AUTH_PARAMS.contains(&name.as_str())),
                "oidc.extra_auth_params must not override protocol parameters the gateway manages (redirect_uri, state, nonce, code_challenge*, scope, response_type, response_mode, client_id) \u{2014} use oidc.scopes for scope; the gateway callback only reads query-mode responses",
            ),
        ),
        (
            "allowed_email_domains",
            array(string())
                .transform(|value, ctx| {
                    let items = value.as_arr().cloned().unwrap_or_default();
                    let domains: Vec<Js> = items
                        .iter()
                        .map(|item| {
                            let trimmed = zod::js_trim(text_of(item));
                            trimmed.strip_prefix('@').unwrap_or(trimmed).to_lowercase()
                        })
                        .filter(|domain| !domain.is_empty())
                        .map(Js::Str)
                        .collect();
                    if !items.is_empty() && domains.is_empty() {
                        ctx.add(custom("allowed_email_domains contains only empty entries after normalization"));
                    }
                    Js::Arr(domains)
                })
                .optional(),
        ),
        (
            "form_action_origins",
            array(string().refine(
                |value| net::safe_url(text_of(value)),
                "each form_action_origin must be an http(s) URL and not target a cloud metadata endpoint",
            ))
            .map(|value| {
                Js::Arr(
                    value
                        .as_arr()
                        .into_iter()
                        .flatten()
                        .map(|item| Js::Str(reqwest::Url::parse(text_of(item)).map(|url| url.origin().ascii_serialization()).unwrap_or_default()))
                        .collect(),
                )
            })
            .refine(
                move |value| value.as_arr().is_some_and(|items| items.iter().all(|item| !csp_free(text_of(item)))),
                "oidc.form_action_origins entries must not contain CSP delimiters (; , quotes or whitespace)",
            )
            .default(Js::Arr(Vec::new())),
        ),
        (
            "allowed_groups",
            array(string())
                .refine(
                    |value| value.as_arr().is_some_and(|items| items.is_empty() || items.iter().any(|item| !zod::js_trim(text_of(item)).is_empty())),
                    "oidc.allowed_groups contains only empty entries",
                )
                .map(|value| {
                    Js::Arr(
                        value
                            .as_arr()
                            .into_iter()
                            .flatten()
                            .map(|item| zod::js_trim(text_of(item)).to_string())
                            .filter(|item| !item.is_empty())
                            .map(Js::Str)
                            .collect(),
                    )
                })
                .optional(),
        ),
        ("google_groups", strict(vec![("service_account_json_path", string().min(1)), ("admin_email", string().email())]).optional()),
    ])
    .refine_at(
        |value| !value.get("groups_jsonpath").truthy() || value.get("groups_claim").as_str() == Some("groups"),
        &["groups_jsonpath"],
        "oidc.groups_jsonpath is read in place of oidc.groups_claim: remove one of the two",
    )
    .super_refine(client_auth_rules)
    .optional()
}

fn session() -> Schema {
    strict(vec![
        (
            "jwt_secret",
            union(vec![string().min(32), array(string().min(32)).min(1)]).map(|value| if matches!(value, Js::Arr(_)) { value } else { Js::Arr(vec![value]) }),
        ),
        ("ttl_hours", coerced().default(Js::Num(1.0))),
    ])
}

fn store() -> Schema {
    strict(vec![
        ("postgres_url", string().regex(pattern(r"^postgres(ql)?://"), "must be postgres:// or postgresql://")),
        ("username", string().optional()),
        ("password", string().optional()),
        ("max_connections", positive_int().default(Js::Num(5.0))),
        ("connect_timeout_seconds", coerced().int().nmin(1.0).nmax(60.0).default(Js::Num(5.0))),
        (
            "readiness_grace_seconds",
            union(vec![num(), string().regex(pattern(r"^[0-9]+$"), "must be a whole number of seconds").map(|value| Js::Num(zod::to_number(&value)))])
                .pipe(num().int().nmin(0.0).nmax(3600.0))
                .default(Js::Num(0.0)),
        ),
    ])
}

fn telemetry() -> Schema {
    strict(vec![
        (
            "forward_to",
            array(strict(vec![
                (
                    "url",
                    string()
                        .refine(|value| net::https_or_local(text_of(value)), "forward_to.url must be https:// (http:// allowed for loopback only)")
                        .refine(
                            |value| net::loopback_url(text_of(value)) || net::safe_url(text_of(value)),
                            "forward_to.url must not target a cloud metadata endpoint",
                        )
                        .refine(
                            |value| !net::loopback_url(text_of(value)) || net::safe_url(text_of(value)),
                            "forward_to.url is a loopback address, which the gateway blocks by default; set CLAUDE_GATEWAY_ALLOW_LOOPBACK=1 in the gateway environment to allow a sidecar collector",
                        ),
                ),
                ("headers", record(string()).default(empty())),
                ("auth", strict(vec![("google", strict(vec![("service_account_json", optional_min1())]))]).optional()),
                ("metrics", boolean().default(Js::Bool(true))),
                ("logs", boolean().default(Js::Bool(false))),
                ("traces", boolean().default(Js::Bool(false))),
            ]))
            .default(Js::Arr(Vec::new())),
        ),
        (
            "resource_attributes",
            record(string())
                .super_refine(|value, ctx| {
                    for (name, entry) in obj(value) {
                        if let Some(problem) = label_problem(&name, text_of(&entry)) {
                            ctx.add(custom_at(vec![key(&name)], problem));
                        }
                    }
                })
                .optional(),
        ),
    ])
    .default(Js::Obj([("forward_to".to_string(), Js::Arr(Vec::new()))].into_iter().collect()))
}

fn email_domain() -> Schema {
    string()
        .min_msg(
            1,
            "match.email_domain is empty \u{2014} an empty domain disables the match and the policy would apply to every authenticated user; set a domain or remove the key",
        )
        .map(|value| {
            let trimmed = zod::js_trim(text_of(&value));
            Js::Str(trimmed.strip_prefix('@').unwrap_or(trimmed).to_lowercase())
        })
        .refine(|value| !text_of(value).is_empty(), "match.email_domain is blank after normalization \u{2014} set a domain or remove the key")
        .refine(
            |value| !text_of(value).chars().any(|c| c == '@' || c == ',' || c.is_whitespace()),
            "match.email_domain contains \"@\", whitespace, or \",\" \u{2014} write one bare domain (e.g. acme.com, not a full email address or a list); the matcher compares a single domain exactly",
        )
        .optional()
}

fn policies() -> Schema {
    object(vec![
        (
            "match",
            strict(vec![
                (
                    "groups",
                    array(string().min_msg(1, "match.groups contains an empty entry \u{2014} set a group name or remove the entry"))
                        .min_msg(1, "match.groups is empty \u{2014} the policy would match no one (and is not a catch-all); list groups or remove the key")
                        .optional(),
                ),
                ("email_domain", email_domain()),
            ])
            .default(empty()),
        ),
        ("code", record(unknown()).optional()),
        ("cli", record(unknown()).optional()),
        ("settings", record(unknown()).optional()),
        ("desktop", record(unknown()).optional()),
        ("serve_to_desktop", boolean().optional()),
    ])
    .strict()
}

fn managed() -> Schema {
    strict(vec![
        ("settings", string().optional()),
        ("policy_mode", one_of(&["first_match", "layered"]).optional()),
        (
            "policies",
            array(policies())
                .super_refine(|value, ctx| {
                    let policies = value.as_arr().cloned().unwrap_or_default();
                    if !policies.iter().any(|policy| policy.get("code").truthy()) {
                        return;
                    }
                    for (index, policy) in policies.iter().enumerate() {
                        for block in ["cli", "settings"] {
                            if !policy.get(block).truthy() {
                                continue;
                            }
                            let message = if policy.get("code").truthy() {
                                format!("this policy has a `code` block and a `{block}` block. Put all its settings into the one `code` block")
                            } else {
                                format!("this file has a `code` block, so this `{block}` block's rules would not reach Claude Desktop's Code tab. Write every block under `code`, or every block under `cli` (terminal Claude Code only). See \"Choose cli or code\" in the gateway configuration docs")
                            };
                            ctx.add(custom_at(vec![Js::Num(index as f64), key(block)], message));
                        }
                    }
                })
                .map(|value| {
                    let policies = value.as_arr().cloned().unwrap_or_default();
                    let under_code = policies.iter().any(|policy| policy.get("code").truthy());
                    Js::Arr(
                        policies
                            .iter()
                            .map(|policy| {
                                let cli = [policy.get("code"), policy.get("cli"), policy.get("settings")]
                                    .into_iter()
                                    .find(|block| !matches!(block, Js::Undefined | Js::Null))
                                    .cloned()
                                    .unwrap_or_else(empty);
                                let mut out: IndexMap<String, Js> = [
                                    ("match".to_string(), policy.get("match").clone()),
                                    ("cli".to_string(), cli),
                                    ("desktop".to_string(), policy.get("desktop").clone()),
                                    ("serve_to_desktop".to_string(), policy.get("serve_to_desktop").clone()),
                                ]
                                .into_iter()
                                .collect();
                                if under_code {
                                    out.insert("underCode".into(), Js::Bool(true));
                                }
                                Js::Obj(out)
                            })
                            .collect(),
                    )
                })
                .optional(),
        ),
    ])
    .optional()
}

fn billing_tag(text: &str) -> bool {
    let length = zod::utf16_len(text);
    (1..=64).contains(&length)
        && !text.to_lowercase().starts_with("anthropic")
        && text.chars().all(|c| c.is_ascii_alphanumeric() || "_.:/=+-@".contains(c))
}

fn admin_key() -> Schema {
    strict(vec![("id", string()), ("key", string().min(32))])
}

fn admin() -> Schema {
    strict(vec![
        ("read_keys", array(admin_key()).default(Js::Arr(Vec::new()))),
        ("write_keys", array(admin_key()).default(Js::Arr(Vec::new()))),
        (
            "admin_groups",
            array(string().min_msg(
                1,
                "admin.admin_groups contains an empty entry \u{2014} an empty entry can pair with an empty IdP group claim and grant admin access; set a group name or remove the entry",
            ))
            .default(Js::Arr(Vec::new())),
        ),
        ("blocked_message", string().optional()),
        ("audit_retention_days", positive_int().default(Js::Num(365.0))),
        ("spend_retention_months", positive_int().default(Js::Num(13.0))),
        ("identity_retention_days", positive_int().default(Js::Num(90.0))),
        ("pooled_conflict_rule", one_of(&["default_order", "priority_list"]).optional()),
        (
            "pooled_priority_order",
            array(string().min(1))
                .max(50)
                .refine(
                    |value| {
                        let items = value.as_arr().cloned().unwrap_or_default();
                        items.iter().map(Js::to_json).collect::<HashSet<_>>().len() == items.len()
                    },
                    "admin.pooled_priority_order lists a group more than once",
                )
                .optional(),
        ),
        ("group_limit_mode", one_of(&["min", "max"]).default(Js::Str("min".into()))),
        (
            "billing_group_tag",
            string()
                .regex(
                    billing_tag,
                    "must be 1 to 64 characters, each an ASCII letter, a digit or one of _ . : / = + - @, and must not start with \"anthropic\" in any letter case",
                )
                .optional(),
        ),
    ])
    .super_refine(|value, ctx| {
        let ids: Vec<String> = ["read_keys", "write_keys"]
            .iter()
            .flat_map(|list| value.get(list).as_arr().cloned().unwrap_or_default())
            .map(|entry| entry.get("id").key_string())
            .collect();
        if let Some(repeated) = ids.iter().enumerate().find(|(index, id)| ids.iter().position(|other| other == *id) != Some(*index)).map(|(_, id)| id) {
            ctx.add(custom(format!("admin key id '{repeated}' is repeated; key ids must be unique for audit attribution")));
        }
        let priority = value.get("pooled_priority_order").as_arr().is_some_and(|order| !order.is_empty());
        if value.get("pooled_conflict_rule").as_str() == Some("priority_list") && !priority {
            ctx.add(custom_at(vec![key("pooled_priority_order")], "admin.pooled_conflict_rule: priority_list needs at least one group in admin.pooled_priority_order"));
        }
    })
    .optional()
}

fn cri() -> Schema {
    strict(vec![
        ("enabled", boolean().default(Js::Bool(false))),
        ("audience", array(string().trim().min(1)).default(Js::Arr(Vec::new()))),
        (
            "jwks_url",
            string()
                .optional()
                .refine(
                    |value| value.is_undefined() || net::loopback_url(text_of(value)),
                    "cri.jwks_url must be a loopback URL \u{2014} it exists for tests against local mocks, and honoring an external URL here would let it substitute the admission authority (its keys would mint CRI principals); remove it to use the pinned Anthropic JWKS",
                )
                .refine(
                    |value| net::loopback_reachable(value.as_str()),
                    "cri.jwks_url targets loopback but CLAUDE_GATEWAY_ALLOW_LOOPBACK is not set \u{2014} safeFetch would block every JWKS fetch at runtime, so as configured the CRI wall could never admit anyone",
                ),
        ),
        (
            "issuer",
            string()
                .refine(
                    |value| net::https_or_local(text_of(value)),
                    "cri.issuer must be https:// (http:// allowed for loopback only) \u{2014} the verification JWKS derives from it",
                )
                .refine(|value| net::loopback_url(text_of(value)) || net::safe_url(text_of(value)), "cri.issuer must not target a cloud metadata endpoint")
                .refine(
                    |value| net::loopback_reachable(value.as_str()),
                    "cri.issuer targets loopback but CLAUDE_GATEWAY_ALLOW_LOOPBACK is not set \u{2014} safeFetch would block every derived-JWKS fetch at runtime, so as configured the CRI wall could never admit anyone",
                )
                .refine(
                    |value| {
                        let text = text_of(value);
                        reqwest::Url::parse(text).is_ok_and(|url| url.as_str() == text) && !text.contains('?') && !text.contains('#')
                    },
                    "cri.issuer must be a canonical URL with no query or fragment \u{2014} the iss pin and the {issuer}/jwks.json derivation both use the exact configured string",
                )
                .refine(
                    |value| !text_of(value).ends_with('/'),
                    "cri.issuer must not end with '/' \u{2014} the gateway pins the token's iss claim to this exact string and derives the verification JWKS URL as {issuer}/jwks.json",
                )
                .optional(),
        ),
        ("org_allowlist", array(string().trim().min(1).map(|value| Js::Str(text_of(&value).to_lowercase()))).default(Js::Arr(Vec::new()))),
        (
            "policy",
            strict(vec![(
                "webhook",
                strict(vec![
                    (
                        "url",
                        string()
                            .refine(|value| net::https_or_local(text_of(value)), "cri.policy.webhook.url must be https:// (http:// allowed for loopback only)")
                            .refine(
                                |value| net::loopback_url(text_of(value)) || net::safe_url(text_of(value)),
                                "cri.policy.webhook.url must not target a cloud metadata endpoint",
                            )
                            .refine(
                                |value| net::loopback_reachable(value.as_str()),
                                "cri.policy.webhook.url targets loopback, which the gateway blocks at runtime unless CLAUDE_GATEWAY_ALLOW_LOOPBACK=1 is set \u{2014} as configured, the policy webhook could never run",
                            ),
                    ),
                    ("timeout_ms", positive_int().nmax(30000.0).default(Js::Num(2000.0))),
                    ("fail_closed", boolean().default(Js::Bool(true))),
                ]),
            )])
            .optional(),
        ),
    ])
    .optional()
}

fn price() -> Schema {
    coerced().positive().nmax(1e4)
}

fn pricing() -> Schema {
    strict(vec![
        ("multiplier", coerced().gt(0.0).nmax(10.0).default(Js::Num(1.0))),
        (
            "overrides",
            array(
                strict(vec![
                    ("upstream", string().min(1)),
                    ("model", string().min(1)),
                    ("input", price()),
                    ("output", price()),
                    ("cache_read", price()),
                    ("cache_write_5m", price().optional()),
                    ("cache_write_1h", price().optional()),
                    ("cache_write", price().optional()),
                    (
                        "long_prompt",
                        strict(vec![
                            ("above_prompt_tokens", positive_int()),
                            ("input", price()),
                            ("output", price()),
                            ("cache_read", price()),
                            ("cache_write_5m", price()),
                            ("cache_write_1h", price()),
                        ])
                        .optional(),
                    ),
                ])
                .transform(|value, ctx| {
                    let either = |own: &str| Some(value.get(own)).filter(|price| !price.is_undefined()).or(Some(value.get("cache_write")).filter(|price| !price.is_undefined())).cloned();
                    let (Some(five), Some(hour)) = (either("cache_write_5m"), either("cache_write_1h")) else {
                        let mut fatal = custom("set cache_write_5m and cache_write_1h, or cache_write as the price for whichever of them is not set");
                        fatal.insert("fatal".into(), Js::Bool(true));
                        ctx.add(fatal);
                        return Js::Undefined;
                    };
                    let mut out = obj(&value);
                    out.shift_remove("cache_write");
                    out.shift_remove("cache_write_5m");
                    out.shift_remove("cache_write_1h");
                    out.insert("cache_write_5m".into(), five);
                    out.insert("cache_write_1h".into(), hour);
                    Js::Obj(out)
                }),
            )
            .default(Js::Arr(Vec::new())),
        ),
    ])
    .optional()
}

pub fn has_managed(managed: &Js) -> bool {
    match managed.get("policies") {
        Js::Arr(policies) => !policies.is_empty(),
        policies if policies.truthy() => true,
        _ => managed.get("settings").truthy(),
    }
}

fn cross_section_rules(value: &Js, ctx: &mut zod::Adder) {
    let at = |segments: Vec<Js>| segments;
    if value.get("enforcement").get("fail_closed_on_error").truthy() && value.get("admin").is_undefined() {
        ctx.add(custom_at(
            at(vec![key("enforcement"), key("fail_closed_on_error")]),
            "has no effect without an `admin:` block \u{2014} spend enforcement only runs when admin is configured",
        ));
    }
    let names: HashSet<String> = value.get("upstreams").as_arr().into_iter().flatten().map(|upstream| upstream.get("name").key_string()).collect();
    for (index, model) in value.get("models").as_arr().into_iter().flatten().enumerate() {
        for upstream in obj(model.get("upstream_model")).keys() {
            if !names.contains(upstream) {
                ctx.add(custom_at(
                    at(vec![key("models"), Js::Num(index as f64), key("upstream_model"), key(upstream)]),
                    format!("references unknown upstream '{upstream}'"),
                ));
            }
        }
    }
    let cri = value.get("cri");
    let cri_on = cri.get("enabled") == &Js::Bool(true);
    let empty_list = |list: &Js| list.as_arr().map_or(0, Vec::len) == 0;
    if cri_on && empty_list(cri.get("audience")) {
        ctx.add(custom_at(at(vec![key("cri"), key("audience")]), "cri.audience must list at least one registered audience value when cri.enabled is true \u{2014} the audience binding is what stops a CRI JWT minted for another org's gateway from replaying here, so a wall with no expected audience would admit no one"));
    }
    if cri_on && empty_list(cri.get("org_allowlist")) {
        ctx.add(custom_at(at(vec![key("cri"), key("org_allowlist")]), "cri.org_allowlist must list at least one Claude Enterprise organization UUID when cri.enabled is true \u{2014} an empty allowlist would admit no one"));
    }
    if value.get("oidc").is_undefined() && !cri_on {
        ctx.add(custom_at(at(vec![key("oidc")]), "oidc is required \u{2014} it may be omitted only for a customer-routed-inference-only deployment (cri.enabled: true)"));
    }
    if !value.get("pricing").is_undefined() && value.get("admin").is_undefined() && !has_managed(value.get("managed")) {
        ctx.add(custom_at(at(vec![key("pricing")]), "has no effect without an `admin:` block or a `managed:` block with at least one policy \u{2014} the spend meter (admin) and the modelPricing pushed to clients (managed) are the only readers"));
    }
    for (index, destination) in value.get("telemetry").get("forward_to").as_arr().into_iter().flatten().enumerate() {
        if !destination.get("auth").truthy() {
            continue;
        }
        for problem in google_auth_problems(text_of(destination.get("url")), destination.get("headers")) {
            ctx.add(custom_at(at(vec![key("telemetry"), key("forward_to"), Js::Num(index as f64), key("auth"), key("google")]), problem));
        }
    }
    let overrides = value.get("pricing").get("overrides").as_arr().cloned().unwrap_or_default();
    for (index, row) in overrides.iter().enumerate() {
        let upstream = text_of(row.get("upstream"));
        if !names.contains(upstream) {
            ctx.add(custom_at(
                at(vec![key("pricing"), key("overrides"), Js::Num(index as f64), key("upstream")]),
                format!("references unknown upstream '{upstream}'"),
            ));
        }
        let model = text_of(row.get("model"));
        if let Some(earlier) =
            overrides[..index].iter().find(|earlier| text_of(earlier.get("upstream")) == upstream && same_priced_model(text_of(earlier.get("model")), model))
        {
            ctx.add(custom_at(
                at(vec![key("pricing"), key("overrides"), Js::Num(index as f64)]),
                format!("duplicates the pricing override for '{}' on upstream '{upstream}'", text_of(earlier.get("model"))),
            ));
        }
    }
}

pub fn config() -> Schema {
    strict(vec![
        ("$schema", string().optional()),
        ("listen", listen()),
        (
            "access_control",
            strict(vec![("allow_cidrs", array(cidr()).default(Js::Arr(Vec::new()))), ("deny_cidrs", array(cidr()).default(Js::Arr(Vec::new())))]).default(empty()),
        ),
        (
            "limits",
            strict(vec![
                ("max_request_bytes", positive_int().default(Js::Num(33554432.0))),
                ("max_request_header_bytes", positive_int().optional()),
                ("max_url_length", positive_int().optional()),
            ])
            .default(empty()),
        ),
        ("rate_limits", strict(vec![("device_authorization", rate(30.0)), ("device_verify", rate(10.0))]).default(empty())),
        (
            "timeouts",
            strict(vec![("upstream_ttfb_ms", positive_int().optional())]).default(empty()).map(|value| match value.get("upstream_ttfb_ms") {
                Js::Undefined => Js::Obj([("upstream_ttfb_ms".to_string(), Js::Num(120000.0))].into_iter().collect()),
                set => Js::Obj([("upstream_ttfb_ms".to_string(), set.clone()), ("operator_set".to_string(), Js::Bool(true))].into_iter().collect()),
            }),
        ),
        (
            "upstreams",
            array(upstream_entry())
                .min(1)
                .map(|value| {
                    Js::Arr(
                        value
                            .as_arr()
                            .into_iter()
                            .flatten()
                            .map(|upstream| {
                                let mut out = obj(upstream);
                                if matches!(out.get("name"), None | Some(Js::Undefined | Js::Null)) {
                                    out.insert("name".into(), upstream.get("provider").clone());
                                }
                                Js::Obj(out)
                            })
                            .collect(),
                    )
                })
                .super_refine(upstream_rules),
        ),
        ("auto_include_builtin_models", boolean().default(Js::Bool(true))),
        (
            "models",
            array(strict(vec![
                ("id", string().min(1)),
                ("label", string().optional()),
                ("description", string().optional()),
                ("upstream_model", record(string()).refine(|value| !obj(value).is_empty(), "upstream_model must set at least one upstream")),
            ]))
            .default(Js::Arr(Vec::new())),
        ),
        ("login_notice", string().map(|value| Js::Str(plain_text(text_of(&value)))).pipe(string().min(1).max(LOGIN_NOTICE_MAX)).optional()),
        ("oidc", oidc()),
        ("session", session()),
        ("store", store()),
        ("telemetry", telemetry()),
        ("managed", managed()),
        ("admin", admin()),
        ("enforcement", strict(vec![("fail_closed_on_error", boolean().default(Js::Bool(false)))]).default(Js::Obj([("fail_closed_on_error".to_string(), Js::Bool(false))].into_iter().collect()))),
        (
            "load_test_mode",
            strict(vec![
                ("enabled", boolean()),
                ("reply_tokens", num().int().nmin(1.0).nmax(1e5).default(Js::Num(750.0))),
                ("reply_seconds", num().nmin(0.0).nmax(600.0).default(Js::Num(9.5))),
            ])
            .optional(),
        ),
        ("cri", cri()),
        ("pricing", pricing()),
    ])
    .super_refine(cross_section_rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixtures_parse_as_the_reference_schema_does() {
        let fixtures = [
            ("valid", include_str!("fixtures/valid.yaml"), include_str!("fixtures/valid.expected")),
            ("scalar", include_str!("fixtures/scalar.yaml"), include_str!("fixtures/scalar.expected")),
            ("many", include_str!("fixtures/many.yaml"), include_str!("fixtures/many.expected")),
            ("cross", include_str!("fixtures/cross.yaml"), include_str!("fixtures/cross.expected")),
            ("key_ec", include_str!("fixtures/key_ec.yaml"), include_str!("fixtures/key_ec.expected")),
            ("key_small", include_str!("fixtures/key_small.yaml"), include_str!("fixtures/key_small.expected")),
            ("key_mismatch", include_str!("fixtures/key_mismatch.yaml"), include_str!("fixtures/key_mismatch.expected")),
            ("key_match", include_str!("fixtures/key_match.yaml"), include_str!("fixtures/key_match.expected")),
            ("key_chain", include_str!("fixtures/key_chain.yaml"), include_str!("fixtures/key_chain.expected")),
            ("key_badcert", include_str!("fixtures/key_badcert.yaml"), include_str!("fixtures/key_badcert.expected")),
            ("key_garbage", include_str!("fixtures/key_garbage.yaml"), include_str!("fixtures/key_garbage.expected")),
            ("key_encrypted", include_str!("fixtures/key_encrypted.yaml"), include_str!("fixtures/key_encrypted.expected")),
        ];
        for (name, yaml, expected) in fixtures {
            let parsed = super::super::yaml::parse(yaml).unwrap();
            let got = match config().parse(&parsed) {
                Ok(_) => "OK".to_string(),
                Err(message) => message,
            };
            assert_eq!(got, expected, "fixture {name}");
        }
    }

    #[test]
    fn jsonpaths_and_labels_follow_the_gateway_rules() {
        assert!(groups_jsonpath("$.realm_access.roles"));
        assert!(groups_jsonpath("$['https://x/groups'][*]"));
        assert!(groups_jsonpath("$.groups[?@.type=='team'].name"));
        assert!(!groups_jsonpath("$[*]") && !groups_jsonpath("groups") && !groups_jsonpath("$.1abc"));
        assert_eq!(label_problem("team", "a b").unwrap(), "label 'team' needs a non-empty value of printable ASCII with no space and none of , ; = \\ \" % (if it comes from a ${VAR}, check that variable's value)");
        assert_eq!(label_problem("User.Email", "x").unwrap(), "label 'User.Email' is reserved: the gateway or Claude sets it. Use another name");
        assert_eq!(plain_text("  \x1b[31mHello\x1b[0m\n\n world  "), "Hello world");
        assert!(same_priced_model("claude-sonnet-4-5", "CLAUDE-SONNET-4-5") && !same_priced_model("a", "b"));
    }
}
