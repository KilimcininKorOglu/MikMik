//! The second sign-in of an organization session. The organization grant
//! reads policy; only the provider grant can authorize inference.
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;

use super::{now_ms, storage};

const CALLBACK: &str = "/gateway-sign-in/callback";
const GOOGLE_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const ENTRA_SCOPE: &str = "https://cognitiveservices.azure.com/.default offline_access";
const UNAVAILABLE: &str = "Your organization's identity provider is not available now. Try again later.";
const REFUSED: &str = "Claude Code could not get a token from your organization's identity provider after you signed in. You can try again or ask your administrator.";
const CHANGED: &str = "The organization sign-in changed while you were signing in. Try again.";
const TIMEOUT: &str = "The sign-in took too long. Try again.";
const WRONG_ISSUER: &str = "The answer in your browser did not come from your organization's identity provider, so Claude Code stopped the sign-in. Tell your administrator.";
const STORAGE: &str = "hybridGatewayIdp";
type Result<T, E = &'static str> = std::result::Result<T, E>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { Google, Workforce, Entra }

pub(crate) struct SignIn {
    kind: Kind,
    org: String,
    binding: String,
    credential: Value,
    pub(crate) base: String,
    pub(crate) project: Option<String>,
    pub(crate) region: String,
}

super::state!(ACTIVE: Option<Arc<SignIn>> = None);
static RENEW: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) fn active() -> Option<Arc<SignIn>> {
    ACTIVE.with(|active| active.clone())
}

fn field<'a>(doc: &'a Value, key: &str) -> Option<&'a str> {
    doc.get(key)?.as_str().filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
}

fn component(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') && !s.starts_with('-') && !s.ends_with('-')
}

fn identity_endpoint(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| UNAVAILABLE)?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err("Your organization's identity provider does not use an https address. Ask your administrator.");
    }
    let host = url.host_str().ok_or(UNAVAILABLE)?.trim_end_matches('.');
    if ["anthropic.com", "claude.ai", "claude.com"].iter().any(|domain| host == *domain || host.strip_suffix(*domain).is_some_and(|prefix| prefix.ends_with('.'))) {
        return Err("Your organization's sign-in settings name an Anthropic address as the identity provider. Ask your administrator.");
    }
    Ok(url)
}

impl SignIn {
    pub(crate) fn provider(&self) -> &'static str {
        if self.kind == Kind::Entra { "foundry" } else { "vertex" }
    }

    pub(crate) fn label(&self) -> &'static str {
        match self.kind {
            Kind::Google => "Google",
            Kind::Workforce => "Google Cloud Workforce Identity",
            Kind::Entra => "Microsoft Entra ID",
        }
    }

    fn from_document(org: &str, doc: &Value) -> Option<Self> {
        if !field(doc, "organizationUuid")?.eq_ignore_ascii_case(org) { return None; }
        let inference = doc.get("settings").unwrap_or(doc).get("inference")?;
        let credential = inference.get("credential")?;
        let kind = match (field(inference, "provider")?, field(credential, "kind")?) {
            ("vertex", "workforce") => Kind::Workforce,
            ("vertex", "interactive") if credential.get("audience").is_some() => Kind::Workforce,
            ("vertex", "interactive" | "oauth") => Kind::Google,
            ("foundry", "interactive" | "entra") => Kind::Entra,
            _ => return None,
        };
        let (base, project, region) = if kind == Kind::Entra {
            let resource = field(inference, "resource").filter(|s| component(s) && s.len() >= 2)?;
            (format!("https://{resource}.services.ai.azure.com/anthropic"), None, String::new())
        } else {
            let project = field(inference, "projectId").filter(|s| component(s))?;
            let region = field(inference, "region").filter(|s| component(s))?;
            let base = match region {
                "global" => "https://aiplatform.googleapis.com/v1".into(),
                "us" | "eu" => format!("https://aiplatform.{region}.rep.googleapis.com/v1"),
                _ => format!("https://{region}-aiplatform.googleapis.com/v1"),
            };
            (base, Some(project.to_string()), region.to_string())
        };
        // Never take a provider token to an alternate host from a cache,
        // environment override, or project setting.
        if inference.get("baseUrl").is_some_and(|url| url.as_str().is_none_or(|url| url.trim_end_matches('/') != base)) { return None; }
        let binding = format!("{:x}", Sha256::digest(inference.to_string()));
        Some(Self { kind, org: org.to_string(), binding, credential: credential.clone(), base, project, region })
    }

    fn login_record<'a>(&self, root: &'a Value) -> Option<&'a Value> {
        let login = root.get("hybridOauth")?;
        field(login, "accessToken")?;
        if login.get("expiresAt").and_then(Value::as_i64).is_some_and(|expires| expires <= now_ms()) { return None; }
        field(login, "organizationUuid")?.eq_ignore_ascii_case(&self.org).then_some(login)
    }

    fn grant<'a>(&self, root: &'a Value) -> Option<&'a Value> {
        let login = self.login_record(root)?;
        let saved = root.get(STORAGE)?;
        (field(saved, "organizationUuid")? == self.org && field(saved, "binding")? == self.binding
            && saved.get("accountUuid") == login.get("accountUuid")).then_some(saved)
    }

    pub(crate) fn bearer(&self) -> Option<String> {
        let root = storage::read();
        let grant = self.grant(&root)?;
        (grant.get("bearerExpiresAt")?.as_i64()? > now_ms()).then(|| field(grant, "gatewayIdpBearer").map(str::to_string))?
    }

    fn save(&self, login: &Value, previous: Option<&Value>, mut grant: Value) -> Result<()> {
        grant["binding"] = json!(self.binding);
        grant["organizationUuid"] = json!(self.org);
        if let Some(account) = login.get("accountUuid") { grant["accountUuid"] = account.clone(); }
        let saved = storage::mutate(|root| {
            if self.login_record(root) != Some(login) || root.get(STORAGE) != previous { return false; }
            root[STORAGE] = grant;
            true
        }).map_err(|_| "Claude Code could not save your sign-in in secure storage. Try signing in again.")?;
        if saved { Ok(()) } else { Err(CHANGED) }
    }

    async fn endpoints(&self, client: &Client) -> Result<Endpoints> {
        let config = &self.credential;
        let client_id = || field(config, "clientId").ok_or(REFUSED);
        match self.kind {
            Kind::Google => Ok(Endpoints {
                authorize: identity_endpoint("https://accounts.google.com/o/oauth2/v2/auth")?,
                token: identity_endpoint("https://oauth2.googleapis.com/token")?,
                client: client_id()?.to_string(), scope: scopes(config, GOOGLE_SCOPE), issuer: Some("https://accounts.google.com".into()), require_issuer: false,
            }),
            Kind::Entra => {
                let tenant = field(config, "tenantId").and_then(crate::org_state::uuid).ok_or(REFUSED)?;
                let base = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0");
                Ok(Endpoints { authorize: identity_endpoint(&format!("{base}/authorize"))?, token: identity_endpoint(&format!("{base}/token"))?,
                    client: client_id()?.to_string(), scope: ENTRA_SCOPE.into(), issuer: Some(format!("https://login.microsoftonline.com/{tenant}/v2.0")), require_issuer: false })
            }
            Kind::Workforce => {
                self.audience()?;
                let oidc = &config["oidc"];
                let issuer = field(oidc, "issuer").ok_or(REFUSED)?;
                let url = identity_endpoint(issuer)?;
                if url.query().is_some() { return Err(REFUSED); }
                let metadata = response(client.get(format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/')))).await?;
                if field(&metadata, "issuer") != Some(issuer) { return Err(WRONG_ISSUER); }
                let mut scope = scopes(oidc, "openid");
                if !scope.split_whitespace().any(|s| s == "openid") { scope.push_str(" openid"); }
                if oidc.get("appendOfflineAccess") != Some(&Value::Bool(false)) && !scope.split_whitespace().any(|s| s == "offline_access") { scope.push_str(" offline_access"); }
                Ok(Endpoints { authorize: identity_endpoint(field(&metadata, "authorization_endpoint").ok_or(REFUSED)?)?,
                    token: identity_endpoint(field(&metadata, "token_endpoint").ok_or(REFUSED)?)?, client: field(oidc, "clientId").ok_or(REFUSED)?.to_string(),
                    scope, issuer: Some(issuer.to_string()), require_issuer: metadata["authorization_response_iss_parameter_supported"] == true })
            }
        }
    }

    fn audience(&self) -> Result<&str> {
        static AUDIENCE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"^//iam\.googleapis\.com/locations/[a-z0-9-]+/workforcePools/[\w.-]+/providers/[\w.-]+$").unwrap()
        });
        field(&self.credential, "audience").filter(|value| AUDIENCE.is_match(value))
            .ok_or("Google Cloud refused this sign-in. Ask your admin to check the Workforce Identity settings.")
    }

    fn exchange_body(&self, tokens: &Value) -> Result<Value> {
        let subject = field(tokens, "id_token").ok_or("Your organization's identity provider did not send an ID token. Ask your administrator to check that its app registration issues ID tokens.")?;
        let mut body = json!({
            "grantType":"urn:ietf:params:oauth:grant-type:token-exchange",
            "requestedTokenType":"urn:ietf:params:oauth:token-type:access_token",
            "subjectTokenType":"urn:ietf:params:oauth:token-type:id_token",
            "subjectToken":subject,
            "audience":self.audience()?,
            "scope":GOOGLE_SCOPE
        });
        if let Some(project) = field(&self.credential, "userProject") {
            body["options"] = json!(json!({"userProject":project}).to_string());
        }
        Ok(body)
    }

    async fn complete(&self, client: &Client, endpoint: &Url, tokens: Value, previous: Option<&Value>) -> Result<Value> {
        let refresh = field(&tokens, "refresh_token").or_else(|| previous.and_then(|grant| field(grant, "refreshToken")));
        if self.kind == Kind::Google && refresh.is_none() {
            return Err("Google sent no token that renews your sign-in. Ask your admin to check that the type of the OAuth client is \"Desktop app\".");
        }
        let exchanged;
        let bearer = if self.kind == Kind::Workforce {
            let body = self.exchange_body(&tokens)?;
            exchanged = response(client.post("https://sts.googleapis.com/v1/token").json(&body)).await.map_err(|_| "Google Cloud refused this sign-in. Ask your admin to check the Workforce Identity settings.")?;
            &exchanged
        } else { &tokens };
        let token = field(bearer, "access_token").filter(|s| s.bytes().all(|b| b.is_ascii_graphic())).ok_or(REFUSED)?;
        let expires = bearer["expires_in"].as_i64().and_then(|seconds| seconds.checked_mul(1000)).and_then(|ms| now_ms().checked_add(ms))
            .or_else(|| super::jwt_expiry(token).map(|exp| (exp * 1000.0) as i64)).ok_or(REFUSED)?;
        if expires <= now_ms() { return Err("By this computer's clock, the token from your organization's identity provider has expired or is about to expire. Check the date and time on this computer. Then sign in again."); }
        Ok(json!({"gatewayIdpBearer":token, "bearerExpiresAt":expires, "refreshToken":refresh, "tokenEndpoint":endpoint.as_str()}))
    }

    async fn run(&self, progress: watch::Sender<String>) -> Result<()> {
        if !self.current() { return Err(CHANGED); }
        let root = storage::read_strict().ok_or(UNAVAILABLE)?;
        let login = self.login_record(&root).ok_or(CHANGED)?;
        let client = client()?;
        let endpoints = self.endpoints(&client).await?;
        let flow = field(&self.credential, "authFlow");
        let tokens = match (self.kind, flow) {
            (_, Some("broker")) => return Err("Your admin can allow browser sign-in on the admin console's Claude Code page."),
            (Kind::Entra, None | Some("device-code")) => endpoints.device(&client, progress).await?,
            (_, None | Some("browser")) => endpoints.browser(&client, self, progress).await?,
            _ => return Err(REFUSED),
        };
        let grant = self.complete(&client, &endpoints.token, tokens, None).await?;
        if !self.current() { return Err(CHANGED); }
        self.save(login, root.get(STORAGE), grant)
    }

    pub(crate) async fn login(&self, progress: watch::Sender<String>) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(600), self.run(progress)).await.map_err(|_| TIMEOUT)?
    }

    fn current(&self) -> bool {
        configured().is_some_and(|other| other.org == self.org && other.binding == self.binding)
    }

    pub(crate) async fn prepare(&self, print: bool) -> Result<()> {
        if !self.current() { return Err("Claude Code did not send this request. Your organization sign-in or this computer's settings changed. Start Claude Code again."); }
        let _guard = RENEW.lock().await;
        let root = storage::read();
        if crate::keychain::read_unavailable() {
            return Err(crate::api::CREDENTIAL_READ_FAILED);
        }
        if self.login_record(&root).is_none() {
            return Err("Claude Code did not send this request: this session's sign-in to your organization has ended. Start Claude Code again.");
        }
        let advice = if print { "Run claude auth login --organization-gateway in a terminal." } else { "Run /login in Claude Code." };
        let saved = self.grant(&root).ok_or(advice)?;
        if field(saved, "gatewayIdpBearer").is_some() && saved["bearerExpiresAt"].as_i64().is_some_and(|expires| expires > now_ms() + 60_000) { return Ok(()); }
        let Some(refresh) = field(saved, "refreshToken") else {
            return if self.bearer().is_some() { Ok(()) } else { Err(advice) };
        };
        let client = client()?;
        let endpoints = self.endpoints(&client).await?;
        // A change to discovery must not move a refresh token to a new server.
        if field(saved, "tokenEndpoint") != Some(endpoints.token.as_str()) { return Err(CHANGED); }
        let mut form = vec![("client_id", endpoints.client.as_str()), ("grant_type", "refresh_token"), ("refresh_token", refresh)];
        if self.kind == Kind::Google {
            if let Some(secret) = field(&self.credential, "clientSecret") { form.push(("client_secret", secret)); }
        }
        let tokens = response(client.post(endpoints.token.clone()).form(&form)).await?;
        let grant = self.complete(&client, &endpoints.token, tokens, Some(saved)).await?;
        if !self.current() { return Err(CHANGED); }
        self.save(&root["hybridOauth"], Some(saved), grant)
    }
}

fn configured() -> Option<SignIn> {
    if super::provider_is_gateway() || crate::config::bare_session() || crate::config::env_set("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
        || (crate::config::use_gateway() && crate::config::env_set("ANTHROPIC_AUTH_TOKEN")) { return None; }
    let path = crate::config::config_dir().join("state/hybrid-settings.json");
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path).ok()?
    };
    #[cfg(windows)]
    let file = crate::platform::at::open_nofollow(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || !crate::platform::owned_by_euid(&meta) || !crate::platform::single_link(&meta)
        || !crate::platform::mode_clear(&meta, 0o022) || meta.len() > 4 * 1024 * 1024 { return None; }
    let org = crate::org_state::live_hybrid_organizations().into_iter().next()?;
    let doc: Value = serde_json::from_reader(std::io::BufReader::new(std::io::Read::take(file, 4 * 1024 * 1024))).ok()?;
    let route = SignIn::from_document(&org, &doc)?;
    let policy = crate::managed_settings::resolve().unwrap_or_default();
    // forceLoginOrgUUID takes priority over the machine's console list.
    let pins = policy.get("forceLoginOrgUUID").or_else(|| policy.get("allowedAdminConsoleOrgUUIDs"));
    let matches_org = |value: &Value| value.as_str().is_some_and(|s| s.eq_ignore_ascii_case(&org));
    if crate::managed_settings::load_failed() || policy.contains_key("forceLoginGatewayUrl") || policy.contains_key("forceLoginMethod")
        || crate::config::env_set("ANTHROPIC_UNIX_SOCKET")
        || pins.is_some_and(|value| !matches_org(value) && !value.as_array().is_some_and(|ids| ids.iter().any(matches_org)))
        || policy.get("allowedProviders").is_some_and(|value| !value.as_array().is_some_and(|items| items.iter().any(|name| name == route.provider())))
        || !crate::managed_jws::stored_copy_trusted(&path, doc.as_object()?) || crate::managed_jws::signed_outside_orgs(&path, None, &[&org]) { return None; }
    Some(route)
}

pub(crate) fn restore() {
    let route = configured().map(Arc::new);
    ACTIVE.with(|active| *active = route);
}

fn scopes(doc: &Value, default: &str) -> String {
    match doc.get("scopes") {
        Some(Value::Array(values)) => values.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
        _ => field(doc, "scopes").unwrap_or(default).to_string(),
    }
}

fn client() -> Result<Client> {
    crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder()).redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(30)).build().map_err(|_| UNAVAILABLE)
}

async fn response(request: reqwest::RequestBuilder) -> Result<Value> {
    let mut answer = request.send().await.map_err(|_| UNAVAILABLE)?;
    let status = answer.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = answer.chunk().await.map_err(|_| UNAVAILABLE)? {
        if bytes.len() + chunk.len() > 1024 * 1024 { return Err(REFUSED); }
        bytes.extend_from_slice(&chunk);
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| REFUSED)?;
    if status.is_success() || (status.as_u16() == 400 && matches!(field(&body, "error"), Some("authorization_pending" | "slow_down"))) { Ok(body) }
    else if field(&body, "error_description").is_some_and(|s| s.contains("AADSTS7000218")) { Err("Microsoft Entra ID ended the sign-in. Ask your admin to turn on \"Allow public client flows\" in the app registration.") }
    else { Err(REFUSED) }
}

struct Endpoints {
    authorize: Url,
    token: Url,
    client: String,
    scope: String,
    issuer: Option<String>,
    require_issuer: bool,
}

impl Endpoints {
    async fn device(&self, client: &Client, progress: watch::Sender<String>) -> Result<Value> {
        let url = self.token.join("devicecode").map_err(|_| REFUSED)?;
        let answer = response(client.post(url).form(&[("client_id", &self.client), ("scope", &self.scope)])).await?;
        let verification = identity_endpoint(field(&answer, "verification_uri").ok_or(REFUSED)?)?;
        let code = field(&answer, "user_code").ok_or(REFUSED)?;
        let device = field(&answer, "device_code").ok_or(REFUSED)?;
        progress.send_replace(format!("Open {verification}\nCode: {code}"));
        let mut interval = answer["interval"].as_u64().unwrap_or(5).max(1);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(answer["expires_in"].as_u64().unwrap_or(600).min(600));
        loop {
            if interval > deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs() { return Err(TIMEOUT); }
            tokio::time::sleep(Duration::from_secs(interval)).await;
            let tokens = response(client.post(self.token.clone()).form(&[("grant_type", "urn:ietf:params:oauth:grant-type:device_code"), ("device_code", device), ("client_id", &self.client)])).await?;
            match field(&tokens, "error") {
                Some("authorization_pending") => continue,
                Some("slow_down") => interval += 5,
                Some(_) => return Err(REFUSED),
                None => return Ok(tokens),
            }
        }
    }

    async fn browser(&self, client: &Client, route: &SignIn, progress: watch::Sender<String>) -> Result<Value> {
        let oidc = &route.credential["oidc"];
        let port = match oidc.get("redirectPort") { None => 0, Some(n) => n.as_u64().and_then(|n| u16::try_from(n).ok()).ok_or(REFUSED)? };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await.map_err(|_| "Claude Code could not listen on the sign-in port. Try again.")?;
        let port = listener.local_addr().map_err(|_| UNAVAILABLE)?.port();
        let host = if field(oidc, "redirectHost") == Some("localhost") || route.kind == Kind::Entra { "localhost" } else { "127.0.0.1" };
        let redirect = format!("http://{host}:{port}{CALLBACK}");
        let state = crate::setup_token::random_b64();
        let verifier = crate::setup_token::random_b64();
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = self.authorize.clone();
        url.query_pairs_mut().append_pair("response_type", "code").append_pair("client_id", &self.client).append_pair("scope", &self.scope)
            .append_pair("redirect_uri", &redirect).append_pair("state", &state).append_pair("code_challenge", &challenge).append_pair("code_challenge_method", "S256");
        if route.kind == Kind::Google {
            url.query_pairs_mut().append_pair("access_type", "offline").append_pair("prompt", "consent");
            if let Some(hint) = field(&route.credential, "loginHint") { url.query_pairs_mut().append_pair("login_hint", hint); }
        }
        let hint = if route.kind == Kind::Google { "If the page in your browser says that the redirect address does not match, ask your admin to check that the type of the OAuth client is \"Desktop app\"." }
            else { "If the sign-in page says the redirect address isn't registered, ask your administrator to add the address ending in /gateway-sign-in/callback at your organization's identity provider." };
        let tunnel = if crate::config::env_set("SSH_CONNECTION") {
            format!("\n\nThe page after sign-in loads only if your browser can reach port {port} on this computer. To load it over SSH, first run this where your browser is: ssh -N -L {port}:127.0.0.1:{port} <this computer>")
        } else { String::new() };
        progress.send_replace(format!("{url}\n\n{hint}{tunnel}"));
        if !crate::tui::login_dialog::no_browser() {
            crate::setup_token::open_browser(url.as_str());
        }
        let code = self.callback(listener, &state).await?;
        let mut form = vec![("grant_type", "authorization_code"), ("code", code.as_str()), ("client_id", &self.client), ("code_verifier", &verifier), ("redirect_uri", &redirect)];
        if route.kind == Kind::Google {
            if let Some(secret) = field(&route.credential, "clientSecret") { form.push(("client_secret", secret)); }
        }
        response(client.post(self.token.clone()).form(&form)).await
    }

    async fn callback(&self, listener: TcpListener, state: &str) -> Result<String> {
        loop {
            let (mut socket, _) = listener.accept().await.map_err(|_| UNAVAILABLE)?;
            let mut line = String::new();
            let mut head = BufReader::new((&mut socket).take(16 * 1024));
            if !matches!(tokio::time::timeout(Duration::from_secs(5), head.read_line(&mut line)).await, Ok(Ok(_))) { continue; }
            let Some(target) = line.strip_prefix("GET ").and_then(|s| s.split_once(' ')).map(|p| p.0) else { continue };
            let answer = self.answer(target, state);
            let (status, body) = match &answer {
                None => ("400 Bad Request", "Sign-in not finished"),
                Some(Err(_)) => ("400 Bad Request", "Close this tab. Then try again from Claude Code."),
                Some(Ok(_)) => ("200 OK", "Close this tab. Claude Code finishes the sign-in."),
            };
            crate::setup_token::respond(&mut socket, status, "Content-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\n", body).await;
            if let Some(answer) = answer { return answer; }
        }
    }

    fn answer(&self, target: &str, state: &str) -> Option<Result<String>> {
        let (path, _) = target.split_once('?')?;
        if path != CALLBACK { return None; }
        let url = Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
        let mut found = None;
        let mut issuer = None;
        let mut code = None;
        let mut denied = false;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "state" if found.is_none() => found = Some(value),
                "iss" if issuer.is_none() => issuer = Some(value),
                "code" if code.is_none() => code = Some(value),
                "state" | "iss" | "code" => return None,
                "error" => denied = true,
                _ => {}
            }
        }
        if found.as_deref() != Some(state) { return None; }
        if (self.require_issuer || issuer.is_some()) && self.issuer.is_some() && issuer.as_deref() != self.issuer.as_deref() { return Some(Err(WRONG_ISSUER)); }
        if denied { return Some(Err("Your organization's identity provider stopped the sign-in in your browser. You can try again or ask your administrator.")); }
        Some(code.filter(|code| !code.is_empty()).map(|code| code.into_owned()).ok_or(REFUSED))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(provider: &str, kind: &str) -> Value {
        json!({"organizationUuid":"org", "settings":{"inference":{
            "provider":provider, "projectId":"cloud-project", "region":"global", "resource":"company",
            "credential":{"kind":kind, "clientId":"client", "tenantId":"11111111-2222-3333-4444-555555555555"}
        }}})
    }

    #[test]
    fn only_the_signed_in_organization_can_select_a_native_provider() {
        let mut doc = document("vertex", "interactive");
        assert!(SignIn::from_document("other", &doc).is_none());
        let google = SignIn::from_document("org", &doc).unwrap();
        assert_eq!(google.base, "https://aiplatform.googleapis.com/v1");
        assert!(google.kind == Kind::Google);
        doc["settings"]["inference"]["credential"]["audience"] = json!("//iam.googleapis.com/locations/global/workforcePools/people/providers/issuer");
        let workforce = SignIn::from_document("org", &doc).unwrap();
        assert!(workforce.kind == Kind::Workforce);
        assert_ne!(workforce.binding, google.binding);
        doc["settings"]["inference"]["baseUrl"] = json!("https://aiplatform.googleapis.com.example.org/v1");
        assert!(SignIn::from_document("org", &doc).is_none());
        assert!(SignIn::from_document("org", &document("vertex", "credentials-file")).is_none());
        let mut foundry = document("foundry", "entra");
        assert_eq!(SignIn::from_document("org", &foundry).unwrap().base, "https://company.services.ai.azure.com/anthropic");
        foundry["settings"]["inference"]["resource"] = json!("company.example.org/");
        assert!(SignIn::from_document("org", &foundry).is_none());
    }

    #[test]
    fn workforce_exchanges_only_an_identity_token_for_the_configured_pool() {
        let mut doc = document("vertex", "workforce");
        let audience = "//iam.googleapis.com/locations/global/workforcePools/people/providers/work";
        doc["settings"]["inference"]["credential"]["audience"] = json!(audience);
        doc["settings"]["inference"]["credential"]["userProject"] = json!("123456");
        let route = SignIn::from_document("org", &doc).unwrap();
        assert!(route.exchange_body(&json!({"access_token":"access"})).is_err());
        let tokens = json!({"id_token":"identity", "access_token":"access", "refresh_token":"private"});
        let exchange = route.exchange_body(&tokens).unwrap();
        assert_eq!(exchange["subjectToken"], "identity");
        assert_eq!(exchange["audience"], audience);
        assert_eq!(exchange["options"], r#"{"userProject":"123456"}"#);
        assert!(!exchange.to_string().contains("private"));
        doc["settings"]["inference"]["credential"]["audience"] = json!("//elsewhere.example");
        assert!(SignIn::from_document("org", &doc).unwrap().exchange_body(&tokens).is_err());
    }

    #[test]
    fn callback_requires_its_path_state_and_advertised_issuer() {
        let endpoints = Endpoints {
            authorize: identity_endpoint("https://issuer.example/auth").unwrap(),
            token: identity_endpoint("https://issuer.example/token").unwrap(),
            client: "client".into(), scope: "openid".into(), issuer: Some("https://issuer.example".into()), require_issuer: true,
        };
        let answer = |target: &str| endpoints.answer(target, "ok");
        assert_eq!(answer("/callback?code=x&state=ok"), None);
        assert_eq!(answer("/gateway-sign-in/callback?state=other&code=x"), None);
        assert_eq!(answer("/gateway-sign-in/callback?state=ok&state=other&code=x"), None);
        assert_eq!(answer("/gateway-sign-in/callback?state=ok&code=x"), Some(Err(WRONG_ISSUER)));
        assert_eq!(answer("/gateway-sign-in/callback?state=ok&iss=https://elsewhere.example&code=x"), Some(Err(WRONG_ISSUER)));
        assert_eq!(answer("/gateway-sign-in/callback?state=ok&iss=https%3A%2F%2Fissuer.example&code=x%2By"), Some(Ok("x+y".into())));
        assert!(identity_endpoint("http://issuer.example/").is_err());
        assert!(identity_endpoint("https://api.anthropic.com./").is_err());
        assert!(identity_endpoint("https://user:password@issuer.example/").is_err());
    }

    #[tokio::test]
    async fn native_browser_sign_ins_accept_only_their_own_issuer() {
        let client = Client::new();
        let google = SignIn::from_document("org", &document("vertex", "interactive")).unwrap().endpoints(&client).await.unwrap();
        let entra = SignIn::from_document("org", &document("foundry", "entra")).unwrap().endpoints(&client).await.unwrap();
        let google_redirect = "/gateway-sign-in/callback?state=ok&code=google&iss=https://accounts.google.com";
        let entra_redirect = "/gateway-sign-in/callback?state=ok&code=entra&iss=https://login.microsoftonline.com/11111111-2222-3333-4444-555555555555/v2.0";
        assert_eq!(google.answer(google_redirect, "ok"), Some(Ok("google".into())));
        assert_eq!(entra.answer(entra_redirect, "ok"), Some(Ok("entra".into())));
        assert_eq!(google.answer(entra_redirect, "ok"), Some(Err(WRONG_ISSUER)));
        assert_eq!(entra.answer(google_redirect, "ok"), Some(Err(WRONG_ISSUER)));
    }

    #[tokio::test]
    async fn provider_grants_reject_unsafe_or_expired_tokens_and_keep_rotated_refreshes() {
        let client = Client::new();
        let route = SignIn::from_document("org", &document("foundry", "entra")).unwrap();
        let endpoint = route.endpoints(&client).await.unwrap().token;
        assert_eq!(endpoint.as_str(), "https://login.microsoftonline.com/11111111-2222-3333-4444-555555555555/oauth2/v2.0/token");
        let old = json!({"refreshToken":"original"});
        let grant = |token: &str, ttl: i64| json!({"access_token":token,"expires_in":ttl});
        assert!(route.complete(&client, &endpoint, grant("unsafe\r\nheader", 300), None).await.is_err());
        assert!(route.complete(&client, &endpoint, grant("stale", 0), None).await.is_err());
        let saved = route.complete(&client, &endpoint, grant("fresh", 300), Some(&old)).await.unwrap();
        assert_eq!(saved["refreshToken"], "original");
        let mut rotated = grant("newer", 300);
        rotated["refresh_token"] = json!("replacement");
        let saved = route.complete(&client, &endpoint, rotated, Some(&saved)).await.unwrap();
        assert_eq!(saved["refreshToken"], "replacement");
        assert_eq!(saved["gatewayIdpBearer"], "newer");
    }

    #[test]
    fn renewal_cannot_replace_another_account_or_a_newer_grant() {
        storage::reset();
        let login = json!({"organizationUuid":"org","accountUuid":"first","accessToken":"test-org-sign-in"});
        storage::mutate(|root| { root["hybridOauth"] = login.clone(); true }).unwrap();
        let route = SignIn::from_document("org", &document("foundry", "entra")).unwrap();
        let grant = json!({"gatewayIdpBearer":"session","bearerExpiresAt":now_ms()+300_000});
        route.save(&login, None, grant.clone()).unwrap();
        assert_eq!(route.bearer().as_deref(), Some("session"));
        assert_eq!(route.save(&login, None, grant.clone()), Err(CHANGED));
        let other = SignIn::from_document("org", &document("vertex", "interactive")).unwrap();
        assert_eq!(other.bearer(), None);
        let previous = storage::read();
        storage::mutate(|root| { root["hybridOauth"]["accountUuid"] = json!("second"); true }).unwrap();
        assert_eq!(route.bearer(), None);
        assert_eq!(route.save(&login, previous.get(STORAGE), grant), Err(CHANGED));
        storage::mutate(|root| {
            root["hybridOauth"] = login.clone();
            root["hybridOauth"]["expiresAt"] = json!(0);
            true
        }).unwrap();
        assert_eq!(route.bearer(), None);
        storage::reset();
    }

    #[test]
    fn organization_lanes_do_not_use_the_google_or_azure_credential_chain() {
        use crate::api::lane::{FoundryAuth, Lane, refresh};
        for (provider, kind) in [("vertex", "workforce"), ("foundry", "entra")] {
            let route = SignIn::from_document("org", &document(provider, kind)).unwrap();
            ACTIVE.with(|active| *active = Some(Arc::new(route)));
            let lane = Lane::resolve("haiku");
            assert_eq!(lane.name(), provider);
            assert!(refresh::waits(&lane).is_none());
            assert!(lane.refusal().is_none());
            match lane {
                Lane::Vertex(vertex, _) => assert_eq!(vertex.project.as_deref(), Some("cloud-project")),
                Lane::Foundry(foundry, _) => assert_eq!(foundry.auth, FoundryAuth::Organization),
                _ => panic!("expected the organization's provider"),
            }
            ACTIVE.with(|active| *active = None);
        }
    }
}
