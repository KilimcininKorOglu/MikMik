use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

use super::check::log;

const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const NO_ADC_FOUND: &str = "Could not load the default credentials. Browse to https://cloud.google.com/docs/authentication/getting-started for more information.";
const EAGER_REFRESH: Duration = Duration::from_secs(300);
const METADATA_HOST: &str = "http://169.254.169.254";
const METADATA_SECONDARY: &str = "http://metadata.google.internal.";

pub enum Source {
    Token(String),
    KeyFile(String),
    Default,
}

#[derive(Clone)]
enum Client {
    ServiceAccount { email: String, key: String, subject: Option<String> },
    AuthorizedUser { client_id: String, client_secret: String, refresh_token: String, token_url: String },
    Impersonated { source: Box<Client>, url: String, delegates: Vec<Value> },
    External(Box<External>),
    ExternalAuthorizedUser { client_id: String, client_secret: String, refresh_token: String, token_url: String },
    Compute,
}

#[derive(Clone)]
struct External {
    audience: String,
    subject_token_type: String,
    token_url: String,
    impersonation_url: Option<String>,
    lifetime: u64,
    client_id: Option<String>,
    client_secret: Option<String>,
    user_project: Option<String>,
    source: Value,
}

struct State {
    client: Option<(Client, Option<String>)>,
    token: Option<(String, Option<Instant>)>,
    warned_short: bool,
}

pub struct Google {
    source: Source,
    upstream: String,
    client: reqwest::Client,
    token_url: String,
    metadata: String,
    state: tokio::sync::Mutex<State>,
}

async fn failed(response: reqwest::Response) -> String {
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let body: Option<Value> = serde_json::from_str(&text).ok();
    match body.as_ref().and_then(|body| body.get("error")) {
        Some(Value::String(error)) => match body.as_ref().and_then(|body| body.get("error_description")).and_then(Value::as_str) {
            Some(description) => format!("{error}: {description}"),
            None => error.clone(),
        },
        Some(Value::Object(error)) => error.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("Request failed with status code {status}")),
        _ => format!("Request failed with status code {status}"),
    }
}

fn expiry(seconds: Option<f64>) -> Option<Instant> {
    seconds.map(|seconds| Instant::now() + Duration::from_secs_f64(seconds.max(0.0)))
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string)
}

impl Google {
    pub fn new(source: Source, upstream: &str, client: reqwest::Client) -> Google {
        let metadata = ["GCE_METADATA_IP", "GCE_METADATA_HOST"].iter().find_map(|name| crate::runtime_env::var(name).ok().filter(|value| !value.is_empty())).unwrap_or_else(|| METADATA_HOST.into());
        let metadata = if metadata.starts_with("http://") || metadata.starts_with("https://") { metadata } else { format!("http://{metadata}") };
        Google { source, upstream: upstream.to_string(), client, token_url: TOKEN_URL.into(), metadata, state: tokio::sync::Mutex::new(State { client: None, token: None, warned_short: false }) }
    }

    #[cfg(test)]
    pub fn with_endpoints(mut self, token_url: &str, metadata: &str) -> Google {
        self.token_url = token_url.into();
        self.metadata = metadata.into();
        self
    }

    pub async fn headers(&self) -> Result<Vec<(String, String)>, String> {
        if let Source::Token(token) = &self.source {
            return Ok(vec![("authorization".into(), format!("Bearer {token}"))]);
        }
        let mut state = self.state.lock().await;
        if state.client.is_none() {
            state.client = Some(self.resolve().await?);
        }
        let (client, quota) = state.client.clone().expect("resolved above");
        let fresh = state.token.as_ref().filter(|(_, expires)| expires.is_none_or(|at| at.saturating_duration_since(Instant::now()) > EAGER_REFRESH)).map(|(token, _)| token.clone());
        let token = match fresh {
            Some(token) => token,
            None => {
                let (token, expires) = self.fetch(&client).await?;
                if matches!(client, Client::External(_)) {
                    let short = expires.is_some_and(|at| at.saturating_duration_since(Instant::now()) <= EAGER_REFRESH);
                    if short && !state.warned_short && !self.upstream.is_empty() {
                        let left = expires.map_or(0, |at| at.saturating_duration_since(Instant::now()).as_secs_f64().round() as u64);
                        log("warn", &format!("upstream {}: Google issued an access token that expires in {left}s, because the token exchanged for it (credential_source in the Google credentials file) expires then. Unless that token is renewed first, requests to this upstream will fail.", self.upstream));
                    }
                    state.warned_short = short;
                }
                state.token = Some((token.clone(), expires));
                token
            }
        };
        let mut headers = vec![("authorization".to_string(), format!("Bearer {token}"))];
        if let Some(project) = quota.or_else(|| crate::runtime_env::var("GOOGLE_CLOUD_QUOTA_PROJECT").ok().filter(|value| !value.is_empty())) {
            headers.push(("x-goog-user-project".into(), project));
        }
        Ok(headers)
    }

    async fn resolve(&self) -> Result<(Client, Option<String>), String> {
        match &self.source {
            Source::KeyFile(path) => {
                let absolute = std::path::absolute(path).unwrap_or_else(|_| path.into());
                let text = std::fs::read_to_string(&absolute).map_err(|error| super::node_error(&error, "open", &absolute.to_string_lossy()))?;
                let json: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
                from_json(&json)
            }
            Source::Default => {
                let variable = crate::runtime_env::var("GOOGLE_APPLICATION_CREDENTIALS").ok().or_else(|| crate::runtime_env::var("google_application_credentials").ok()).filter(|value| !value.is_empty());
                if let Some(path) = variable {
                    return from_file(&path).map_err(|message| format!("Unable to read the credential file specified by the GOOGLE_APPLICATION_CREDENTIALS environment variable: {message}"));
                }
                let gcloud = match crate::runtime_env::var_os("APPDATA").filter(|value| cfg!(windows) && !value.is_empty()) {
                    Some(app_data) => Some(std::path::PathBuf::from(app_data).join("gcloud")),
                    None => crate::platform::home_dir().map(|home| home.join(".config").join("gcloud")),
                };
                if let Some(gcloud) = gcloud {
                    let known = gcloud.join("application_default_credentials.json");
                    if known.exists() {
                        return from_file(&known.to_string_lossy());
                    }
                }
                if self.on_gce().await? {
                    return Ok((Client::Compute, None));
                }
                Err(NO_ADC_FOUND.into())
            }
            Source::Token(_) => unreachable!("token sources need no client"),
        }
    }

    async fn on_gce(&self) -> Result<bool, String> {
        if let Ok(detection) = crate::runtime_env::var("METADATA_SERVER_DETECTION") {
            let detection = detection.trim().to_lowercase();
            match detection.as_str() {
                "assume-present" => return Ok(true),
                "none" => return Ok(false),
                "bios-only" => return Ok(resident()),
                "ping-only" => {}
                _ => return Err(format!("Unknown `METADATA_SERVER_DETECTION` env variable. Got `{detection}`, but it should be `assume-present`, `none`, `bios-only`, `ping-only`, or unset")),
            }
        }
        if resident() {
            return Ok(true);
        }
        let ping = |base: String| {
            let client = self.client.clone();
            async move {
                let response = client.get(format!("{base}/computeMetadata/v1/instance")).header("Metadata-Flavor", "Google").timeout(Duration::from_secs(3)).send().await.ok()?;
                (response.headers().get("metadata-flavor").and_then(|value| value.to_str().ok()) == Some("Google")).then_some(())
            }
        };
        let custom = crate::runtime_env::var("GCE_METADATA_IP").is_ok() || crate::runtime_env::var("GCE_METADATA_HOST").is_ok();
        if custom || self.metadata != METADATA_HOST {
            return Ok(ping(self.metadata.clone()).await.is_some());
        }
        let (first, second) = futures_util::join!(ping(METADATA_HOST.into()), ping(METADATA_SECONDARY.trim_end_matches('/').into()));
        Ok(first.is_some() || second.is_some())
    }

    async fn fetch(&self, client: &Client) -> Result<(String, Option<Instant>), String> {
        match client {
            Client::ServiceAccount { email, key, subject } => {
                let now = chrono::Utc::now().timestamp();
                let mut claims = json!({"iss": email, "scope": SCOPE, "aud": TOKEN_URL, "exp": now + 3600, "iat": now});
                if let Some(subject) = subject {
                    claims["sub"] = json!(subject);
                }
                let assertion = super::oidc::sign_rs256(&json!({"alg": "RS256", "typ": "JWT"}), &claims, key)?;
                self.token_form(&self.token_url, &[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &assertion)], None).await
            }
            Client::AuthorizedUser { client_id, client_secret, refresh_token, token_url } => {
                let url = if token_url == TOKEN_URL { self.token_url.clone() } else { token_url.clone() };
                self.token_form(&url, &[("refresh_token", refresh_token), ("client_id", client_id), ("client_secret", client_secret), ("grant_type", "refresh_token")], None).await
            }
            Client::ExternalAuthorizedUser { client_id, client_secret, refresh_token, token_url } => {
                let basic = base64::engine::general_purpose::STANDARD.encode(format!("{client_id}:{client_secret}"));
                self.token_form(token_url, &[("grant_type", "refresh_token"), ("refresh_token", refresh_token)], Some(format!("Basic {basic}"))).await
            }
            Client::Impersonated { source, url, delegates } => {
                let (source_token, _) = Box::pin(self.fetch(source)).await?;
                self.impersonate(url, &source_token, delegates, 3600).await
            }
            Client::External(external) => self.exchange(external).await,
            Client::Compute => {
                let url = format!("{}/computeMetadata/v1/instance/service-accounts/default/token?scopes={}", self.metadata, SCOPE);
                let response = self.client.get(&url).header("Metadata-Flavor", "Google").send().await.map_err(|error| format!("Could not refresh access token: {}", super::upstream::fetch_error(&error)))?;
                let status = response.status().as_u16();
                if status >= 300 {
                    let message = format!("Could not refresh access token: {}", failed(response).await);
                    return Err(match status {
                        403 => format!("A Forbidden error was returned while attempting to retrieve an access token for the Compute Engine built-in service account. This may be because the Compute Engine instance does not have the correct permission scopes specified: {message}"),
                        404 => format!("A Not Found error was returned while attempting to retrieve an accesstoken for the Compute Engine built-in service account. This may be because the Compute Engine instance does not have any permission scopes specified: {message}"),
                        _ => message,
                    });
                }
                let body: Value = response.json().await.map_err(|error| error.to_string())?;
                let token = text(&body, "access_token").ok_or("No access token in the metadata server's answer")?;
                Ok((token, expiry(body.get("expires_in").and_then(Value::as_f64))))
            }
        }
    }

    async fn token_form(&self, url: &str, form: &[(&str, &str)], authorization: Option<String>) -> Result<(String, Option<Instant>), String> {
        let mut request = self.client.post(url).form(form).timeout(Duration::from_secs(10));
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        let response = request.send().await.map_err(|error| super::upstream::fetch_error(&error))?;
        if !response.status().is_success() {
            return Err(failed(response).await);
        }
        let body: Value = response.json().await.map_err(|error| error.to_string())?;
        let token = text(&body, "access_token").ok_or("No access token in response.")?;
        Ok((token, expiry(body.get("expires_in").and_then(Value::as_f64))))
    }

    async fn impersonate(&self, url: &str, bearer: &str, delegates: &[Value], lifetime: u64) -> Result<(String, Option<Instant>), String> {
        let response = self
            .client
            .post(url)
            .bearer_auth(bearer)
            .json(&json!({"delegates": delegates, "scope": [SCOPE], "lifetime": format!("{lifetime}s")}))
            .send()
            .await
            .map_err(|error| super::upstream::fetch_error(&error))?;
        if !response.status().is_success() {
            return Err(failed(response).await);
        }
        let body: Value = response.json().await.map_err(|error| error.to_string())?;
        let token = text(&body, "accessToken").ok_or("No access token in response.")?;
        let expires = body.get("expireTime").and_then(Value::as_str).and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok()).map(|at| Instant::now() + (at.with_timezone(&chrono::Utc) - chrono::Utc::now()).to_std().unwrap_or_default());
        Ok((token, expires))
    }

    async fn exchange(&self, external: &External) -> Result<(String, Option<Instant>), String> {
        let subject = self.subject_token(external).await?;
        let mut form: Vec<(&str, String)> = vec![
            ("grant_type", "urn:ietf:params:oauth:grant-type:token-exchange".into()),
            ("audience", external.audience.clone()),
            ("scope", SCOPE.into()),
            ("requested_token_type", "urn:ietf:params:oauth:token-type:access_token".into()),
            ("subject_token", subject),
            ("subject_token_type", external.subject_token_type.clone()),
        ];
        if external.impersonation_url.is_none() {
            if let Some(project) = &external.user_project {
                form.push(("options", json!({"userProject": project}).to_string()));
            }
        }
        let mut request = self.client.post(&external.token_url).form(&form);
        if let (Some(id), Some(secret)) = (&external.client_id, &external.client_secret) {
            request = request.header("authorization", format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"))));
        }
        let response = request.send().await.map_err(|error| super::upstream::fetch_error(&error))?;
        if !response.status().is_success() {
            return Err(failed(response).await);
        }
        let body: Value = response.json().await.map_err(|error| error.to_string())?;
        let token = text(&body, "access_token").ok_or("No access token in response.")?;
        match &external.impersonation_url {
            Some(url) => self.impersonate(url, &token, &[], external.lifetime).await,
            None => Ok((token, expiry(body.get("expires_in").and_then(Value::as_f64)))),
        }
    }

    async fn subject_token(&self, external: &External) -> Result<String, String> {
        let source = &external.source;
        if source.get("environment_id").and_then(Value::as_str).is_some_and(|id| id.starts_with("aws")) {
            return self.aws_subject(external).await;
        }
        if let Some(executable) = source.get("executable") {
            return executable_subject(executable, external).await;
        }
        let format = source.get("format");
        let kind = format.and_then(|format| format.get("type")).and_then(Value::as_str).unwrap_or("text");
        if kind != "json" && kind != "text" {
            return Err(format!("Invalid credential_source format \"{kind}\""));
        }
        let field = format.and_then(|format| format.get("subject_token_field_name")).and_then(Value::as_str);
        if kind == "json" && field.is_none() {
            return Err("Missing subject_token_field_name for JSON credential_source format".into());
        }
        let pick = |raw: String| -> Option<String> {
            match field {
                Some(field) if kind == "json" => serde_json::from_str::<Value>(&raw).ok()?.get(field)?.as_str().map(str::to_string),
                _ => Some(raw),
            }
        };
        if let Some(file) = source.get("file").and_then(Value::as_str) {
            let raw = std::fs::read_to_string(file).map_err(|error| super::node_error(&error, "open", file))?;
            return pick(raw).filter(|token| !token.is_empty()).ok_or_else(|| "Unable to parse the subject_token from the credential_source file".into());
        }
        if let Some(url) = source.get("url").and_then(Value::as_str) {
            let mut request = self.client.get(url);
            if let Some(headers) = source.get("headers").and_then(Value::as_object) {
                for (name, value) in headers {
                    request = request.header(name.as_str(), value.as_str().unwrap_or(""));
                }
            }
            let response = request.send().await.map_err(|error| super::upstream::fetch_error(&error))?;
            if !response.status().is_success() {
                return Err(failed(response).await);
            }
            let raw = response.text().await.map_err(|error| error.to_string())?;
            return pick(raw).filter(|token| !token.is_empty()).ok_or_else(|| "Unable to parse the subject_token from the credential_source URL".into());
        }
        Err("No valid Identity Pool \"credential_source\" provided, must be either file, url, or certificate.".into())
    }

    async fn aws_subject(&self, external: &External) -> Result<String, String> {
        let source = &external.source;
        let session = match source.get("imdsv2_session_token_url").and_then(Value::as_str) {
            Some(url) => Some(self.client.put(url).header("x-aws-ec2-metadata-token-ttl-seconds", "300").send().await.map_err(|error| super::upstream::fetch_error(&error))?.text().await.map_err(|error| error.to_string())?),
            None => None,
        };
        let metadata_get = |url: String| {
            let mut request = self.client.get(url);
            if let Some(token) = &session {
                request = request.header("x-aws-ec2-metadata-token", token.clone());
            }
            request
        };
        let region = match crate::runtime_env::var("AWS_REGION").ok().or_else(|| crate::runtime_env::var("AWS_DEFAULT_REGION").ok()).filter(|value| !value.is_empty()) {
            Some(region) => region,
            None => {
                let url = source.get("region_url").and_then(Value::as_str).ok_or("Unable to determine AWS region due to missing \"options.credential_source.region_url\"")?;
                let zone = metadata_get(url.to_string()).send().await.map_err(|error| super::upstream::fetch_error(&error))?.text().await.map_err(|error| error.to_string())?;
                zone[..zone.len().saturating_sub(1)].to_string()
            }
        };
        let creds = match crate::api::lane::chain_creds().filter(|_| crate::runtime_env::var("AWS_ACCESS_KEY_ID").is_ok()) {
            Some(creds) => creds,
            None => {
                let url = source.get("url").and_then(Value::as_str).ok_or("Unable to determine AWS role name due to missing \"options.credential_source.url\"")?;
                let role = metadata_get(url.to_string()).send().await.map_err(|error| super::upstream::fetch_error(&error))?.text().await.map_err(|error| error.to_string())?;
                let body: Value = metadata_get(format!("{url}/{role}")).send().await.map_err(|error| super::upstream::fetch_error(&error))?.json().await.map_err(|error| error.to_string())?;
                crate::api::lane::Creds { access_key: text(&body, "AccessKeyId").unwrap_or_default(), secret_key: text(&body, "SecretAccessKey").unwrap_or_default(), session_token: text(&body, "Token") }
            }
        };
        let template = source.get("regional_cred_verification_url").and_then(Value::as_str).ok_or("No valid AWS \"credential_source\" provided")?;
        let url = template.replace("{region}", &region);
        let parsed = reqwest::Url::parse(&url).map_err(|error| error.to_string())?;
        let target = vec![("x-goog-cloud-target-resource".to_string(), external.audience.clone())];
        let mut signed: Vec<(String, String)> = target.clone();
        signed.push(("host".into(), crate::api::lane::host_of(&parsed)));
        let path = format!("{}{}", parsed.path(), parsed.query().map(|query| format!("?{query}")).unwrap_or_default());
        let (authorization, date) = crate::api::lane::sign(&creds, &region, "sts", "POST", &path, &signed, b"");
        let mut headers = vec![json!({"key": "x-amz-date", "value": date}), json!({"key": "authorization", "value": authorization}), json!({"key": "host", "value": crate::api::lane::host_of(&parsed)})];
        if let Some(token) = &creds.session_token {
            headers.push(json!({"key": "x-amz-security-token", "value": token}));
        }
        headers.push(json!({"key": "x-goog-cloud-target-resource", "value": external.audience}));
        let request = json!({"url": url, "method": "POST", "headers": headers}).to_string();
        Ok(reqwest::Url::parse_with_params("http://localhost/", &[("t", request)]).map(|url| url.query().unwrap_or("").trim_start_matches("t=").replace('+', "%20")).unwrap_or_default())
    }
}

async fn executable_subject(executable: &Value, external: &External) -> Result<String, String> {
    if crate::runtime_env::var("GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES").ok().as_deref() != Some("1") {
        return Err("Pluggable Auth executables need to be explicitly allowed to run by setting the GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES environment Variable to 1.".into());
    }
    let command = executable.get("command").and_then(Value::as_str).filter(|command| !command.is_empty()).ok_or("No valid Pluggable Auth \"credential_source\" provided.")?;
    let timeout = executable.get("timeout_millis").and_then(Value::as_u64).unwrap_or(30000);
    if !(5000..=120000).contains(&timeout) {
        return Err(format!("Timeout must be between {} and {} milliseconds.", 5000, 120000));
    }
    let mut parts = command.split(' ');
    let program = parts.next().unwrap_or("");
    let mut process = crate::platform::command_async(program);
    process.args(parts).env("GOOGLE_EXTERNAL_ACCOUNT_AUDIENCE", &external.audience).env("GOOGLE_EXTERNAL_ACCOUNT_TOKEN_TYPE", &external.subject_token_type).env("GOOGLE_EXTERNAL_ACCOUNT_INTERACTIVE", "0");
    if let Some(url) = &external.impersonation_url {
        if let Some(email) = url.rsplit('/').next().and_then(|last| last.strip_suffix(":generateAccessToken")) {
            process.env("GOOGLE_EXTERNAL_ACCOUNT_IMPERSONATED_EMAIL", email);
        }
    }
    if let Some(file) = executable.get("output_file").and_then(Value::as_str) {
        process.env("GOOGLE_EXTERNAL_ACCOUNT_OUTPUT_FILE", file);
    }
    let output = tokio::time::timeout(Duration::from_millis(timeout), process.output()).await.map_err(|_| "The executable failed to finish within the timeout specified.".to_string())?.map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("The executable failed with exit code: {}", output.status.code().unwrap_or(-1)));
    }
    let answer: Value = serde_json::from_slice(&output.stdout).map_err(|error| format!("The executable returned an invalid response: {error}"))?;
    if answer.get("success") != Some(&Value::Bool(true)) {
        return Err(format!("{} - {}", answer.get("code").and_then(Value::as_str).unwrap_or(""), answer.get("message").and_then(Value::as_str).unwrap_or("")));
    }
    let kind = answer.get("token_type").and_then(Value::as_str).unwrap_or("");
    let token = if kind == "urn:ietf:params:oauth:token-type:saml2" { answer.get("saml_response") } else { answer.get("id_token") };
    token.and_then(Value::as_str).map(str::to_string).ok_or_else(|| "Executable response must contain a token.".into())
}

fn resident() -> bool {
    if ["CLOUD_RUN_JOB", "FUNCTION_NAME", "K_SERVICE"].iter().any(|name| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty())) {
        return true;
    }
    cfg!(target_os = "linux") && std::path::Path::new("/sys/class/dmi/id/bios_date").exists() && std::fs::read_to_string("/sys/class/dmi/id/bios_vendor").is_ok_and(|vendor| vendor.contains("Google"))
}

fn from_file(path: &str) -> Result<(Client, Option<String>), String> {
    let real = crate::platform::canonicalize(path).map_err(|error| format!("The file at {path} does not exist, or it is not a file. {}", super::node_error(&error, "lstat", path)))?;
    if !real.is_file() {
        return Err(format!("The file at {} does not exist, or it is not a file. ", real.to_string_lossy()));
    }
    let text = std::fs::read_to_string(&real).map_err(|error| super::node_error(&error, "open", &real.to_string_lossy()))?;
    let json: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    from_json(&json)
}

fn from_json(json: &Value) -> Result<(Client, Option<String>), String> {
    let quota = text(json, "quota_project_id");
    let kind = json.get("type").and_then(Value::as_str).unwrap_or("");
    let client = match kind {
        "authorized_user" => {
            let field = |name: &str| text(json, name).ok_or_else(|| format!("The incoming JSON object does not contain a {name} field"));
            Client::AuthorizedUser { client_id: field("client_id")?, client_secret: field("client_secret")?, refresh_token: field("refresh_token")?, token_url: TOKEN_URL.into() }
        }
        "impersonated_service_account" => {
            let source = json.get("source_credentials").ok_or("The incoming JSON object does not contain a source_credentials field")?;
            let url = text(json, "service_account_impersonation_url").ok_or("The incoming JSON object does not contain a service_account_impersonation_url field")?;
            if url.len() > 256 {
                return Err(format!("Target principal is too long: {url}"));
            }
            if !url.ends_with(":generateAccessToken") && !url.ends_with(":generateIdToken") {
                return Err(format!("Cannot extract target principal from {url}"));
            }
            let delegates = json.get("delegates").and_then(Value::as_array).cloned().unwrap_or_default();
            Client::Impersonated { source: Box::new(from_json(source)?.0), url, delegates }
        }
        "external_account" => {
            let source = json.get("credential_source").cloned().ok_or("No valid Identity Pool \"credential_source\" provided, must be either file, url, or certificate.")?;
            Client::External(Box::new(External {
                audience: text(json, "audience").unwrap_or_default(),
                subject_token_type: text(json, "subject_token_type").unwrap_or_default(),
                token_url: text(json, "token_url").unwrap_or_else(|| "https://sts.googleapis.com/v1/token".into()),
                impersonation_url: text(json, "service_account_impersonation_url"),
                lifetime: json.get("service_account_impersonation").and_then(|value| value.get("token_lifetime_seconds")).and_then(Value::as_u64).unwrap_or(3600),
                client_id: text(json, "client_id"),
                client_secret: text(json, "client_secret"),
                user_project: text(json, "workforce_pool_user_project"),
                source,
            }))
        }
        "external_account_authorized_user" => Client::ExternalAuthorizedUser {
            client_id: text(json, "client_id").unwrap_or_default(),
            client_secret: text(json, "client_secret").unwrap_or_default(),
            refresh_token: text(json, "refresh_token").unwrap_or_default(),
            token_url: text(json, "token_url").unwrap_or_else(|| "https://sts.googleapis.com/v1/oauthtoken".into()),
        },
        _ => {
            let email = text(json, "client_email").ok_or("The incoming JSON object does not contain a client_email field")?;
            let key = text(json, "private_key").ok_or("The incoming JSON object does not contain a private_key field")?;
            Client::ServiceAccount { email, key, subject: None }
        }
    };
    Ok((client, quota))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use super::super::http::{self, Request, Response};
    use futures_util::FutureExt;
    use std::sync::{Arc, Mutex};

    #[test]
    fn credential_files_pick_their_client_by_type() {
        let (client, quota) = from_json(&json!({"type": "authorized_user", "client_id": "c", "client_secret": "s", "refresh_token": "r", "quota_project_id": "billing"})).unwrap();
        assert!(matches!(client, Client::AuthorizedUser { .. }));
        assert_eq!(quota.as_deref(), Some("billing"));
        assert_eq!(from_json(&json!({"type": "authorized_user", "client_id": "c"})).err().as_deref(), Some("The incoming JSON object does not contain a client_secret field"));
        assert!(matches!(from_json(&json!({"type": "external_account", "audience": "a", "subject_token_type": "t", "credential_source": {"file": "/x"}})).unwrap().0, Client::External(_)));
        assert_eq!(from_json(&json!({"type": "service_account"})).err().as_deref(), Some("The incoming JSON object does not contain a client_email field"));
    }

    pub(in crate::gateway) type Seen = Arc<Mutex<Vec<(String, String, Vec<(String, String)>, String)>>>;

    pub(in crate::gateway) async fn fake(answer: impl Fn(&Request) -> Response + Send + Sync + 'static) -> (String, Seen) {
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let answer = Arc::new(answer);
        let handler: http::Handler = Arc::new(move |request: Request| {
            let url = request.parsed_url();
            record.lock().unwrap().push((
                request.method.clone(),
                format!("{}{}", url.path(), url.query().map(|query| format!("?{query}")).unwrap_or_default()),
                request.headers.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect(),
                String::from_utf8_lossy(&request.body).into_owned(),
            ));
            let reply = answer(&request);
            async move { reply }.boxed()
        });
        let server = http::serve("127.0.0.1", 0, None, 1 << 20, handler).await.unwrap();
        (format!("http://127.0.0.1:{}", server.port), seen)
    }

    fn file(name: &str, body: &Value) -> String {
        let dir = std::env::temp_dir().join(format!("gateway-google-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("credentials.json");
        std::fs::write(&path, body.to_string()).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn default_credentials_fall_back_to_the_metadata_server() {
        let (metadata, seen) = fake(|request: &Request| match request.parsed_url().path() {
            "/computeMetadata/v1/instance" => Response::text(200, "").with_header("metadata-flavor", "Google"),
            "/computeMetadata/v1/instance/service-accounts/default/token" => Response::json(200, &json!({"access_token": "ya29.metadata", "expires_in": 3599, "token_type": "Bearer"})),
            _ => Response::text(404, "nope"),
        })
        .await;
        let google = Google::new(Source::Default, "vx", reqwest::Client::new()).with_endpoints("http://127.0.0.1:9/token", &metadata);
        let headers = google.headers().await.unwrap();
        assert_eq!(headers[0], ("authorization".to_string(), "Bearer ya29.metadata".to_string()));
        assert_eq!(google.headers().await.unwrap()[0].1, "Bearer ya29.metadata");
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls.len(), 2, "the token is kept until five minutes before it expires: {calls:?}");
        assert_eq!(calls[1].1, "/computeMetadata/v1/instance/service-accounts/default/token?scopes=https://www.googleapis.com/auth/cloud-platform");
        assert!(calls.iter().all(|(_, _, headers, _)| headers.iter().any(|(name, value)| name == "metadata-flavor" && value == "Google")));
    }

    #[tokio::test]
    async fn a_metadata_server_that_refuses_the_token_is_worded_as_google_auth_words_it() {
        let (metadata, _) = fake(|request: &Request| match request.parsed_url().path() {
            "/computeMetadata/v1/instance" => Response::text(200, "").with_header("metadata-flavor", "Google"),
            _ => Response::json(403, &json!({"error": "access_denied", "error_description": "scopes missing"})),
        })
        .await;
        let google = Google::new(Source::Default, "vx", reqwest::Client::new()).with_endpoints("http://127.0.0.1:9/token", &metadata);
        assert_eq!(
            google.headers().await.err().unwrap(),
            "A Forbidden error was returned while attempting to retrieve an access token for the Compute Engine built-in service account. This may be because the Compute Engine instance does not have the correct permission scopes specified: Could not refresh access token: access_denied: scopes missing"
        );
        let (silent, _) = fake(|_| Response::text(404, "not google")).await;
        let none = Google::new(Source::Default, "vx", reqwest::Client::new()).with_endpoints("http://127.0.0.1:9/token", &silent);
        assert_eq!(none.headers().await.err().as_deref(), Some(NO_ADC_FOUND));
    }

    #[tokio::test]
    async fn a_credentials_file_refreshes_its_user_token_and_names_its_quota_project() {
        let (token, seen) = fake(|_| Response::json(200, &json!({"access_token": "ya29.user", "expires_in": 3600}))).await;
        let path = file("user", &json!({"type": "authorized_user", "client_id": "cid", "client_secret": "csecret", "refresh_token": "1//refresh", "quota_project_id": "billing-proj"}));
        let google = Google::new(Source::KeyFile(path), "gc", reqwest::Client::new()).with_endpoints(&format!("{token}/token"), "http://127.0.0.1:9");
        assert_eq!(google.headers().await.unwrap(), [("authorization".to_string(), "Bearer ya29.user".to_string()), ("x-goog-user-project".to_string(), "billing-proj".to_string())]);
        google.headers().await.unwrap();
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].0.as_str(), calls[0].1.as_str()), ("POST", "/token"));
        assert_eq!(calls[0].3, "refresh_token=1%2F%2Frefresh&client_id=cid&client_secret=csecret&grant_type=refresh_token");
        let missing = Google::new(Source::KeyFile("/nonexistent/gateway/key.json".into()), "gc", reqwest::Client::new());
        let key_path = std::path::absolute("/nonexistent/gateway/key.json").unwrap();
        assert_eq!(missing.headers().await.err(), Some(format!("ENOENT: no such file or directory, open '{}'", key_path.display())));
    }

    #[tokio::test]
    async fn an_external_account_token_about_to_expire_is_warned_about_once() {
        let (sts, seen) = fake(|_| Response::json(200, &json!({"access_token": "ya29.federated", "expires_in": 120, "token_type": "Bearer"}))).await;
        let subject = std::env::temp_dir().join(format!("gateway-google-subject-{}", std::process::id()));
        std::fs::write(&subject, "subject-jwt").unwrap();
        let path = file("external", &json!({"type": "external_account", "audience": "//iam.googleapis.com/projects/1/locations/global/workloadIdentityPools/p/providers/q", "subject_token_type": "urn:ietf:params:oauth:token-type:jwt", "token_url": format!("{sts}/v1/token"), "credential_source": {"file": subject.to_string_lossy()}}));
        let google = Google::new(Source::KeyFile(path), "ext822", reqwest::Client::new());
        assert_eq!(google.headers().await.unwrap()[0].1, "Bearer ya29.federated");
        google.headers().await.unwrap();
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls.len(), 2, "a token that close to expiring is fetched again");
        assert!(calls[0].3.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange") && calls[0].3.contains("subject_token=subject-jwt"));
        let warned = super::super::check::LINES.lock().unwrap().iter().filter(|line| line.starts_with("warn upstream ext822: Google issued an access token that expires in ")).cloned().collect::<Vec<_>>();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].ends_with("s, because the token exchanged for it (credential_source in the Google credentials file) expires then. Unless that token is renewed first, requests to this upstream will fail."));
        assert!(warned[0].contains("expires in 120s") || warned[0].contains("expires in 119s"));
    }
}
