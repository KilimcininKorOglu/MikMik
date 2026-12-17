use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

pub const SCOPE: &str = "https://cognitiveservices.azure.com/.default";
const AUTHORITY: &str = "https://login.microsoftonline.com";
const IMDS: &str = "http://169.254.169.254";

#[derive(Debug)]
enum Failure {
    Unavailable(String),
    Failed(String),
}

fn unavailable(message: impl Into<String>) -> Failure {
    Failure::Unavailable(message.into())
}

type Token = (String, Option<Instant>);

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().filter(|value| !value.is_empty())
}

pub struct Azure {
    client: reqwest::Client,
    cached: tokio::sync::Mutex<Option<Token>>,
    imds: String,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Environment,
    Workload,
    Managed,
    Cli,
    PowerShell,
    DeveloperCli,
}

fn chain() -> Result<Vec<Kind>, String> {
    let production = [Kind::Environment, Kind::Workload, Kind::Managed];
    let developer = [Kind::Cli, Kind::PowerShell, Kind::DeveloperCli];
    match crate::runtime_env::var("AZURE_TOKEN_CREDENTIALS").ok().map(|value| value.trim().to_lowercase()) {
        None => Ok(production.into_iter().chain(developer).collect()),
        Some(value) if value == "prod" => Ok(production.to_vec()),
        Some(value) if value == "dev" => Ok(developer.to_vec()),
        Some(_) => Err(format!("Invalid value for AZURE_TOKEN_CREDENTIALS = {}. Valid values are 'prod' or 'dev'.", crate::runtime_env::var("AZURE_TOKEN_CREDENTIALS").unwrap_or_default())),
    }
}

fn resource(scope: &str) -> &str {
    scope.strip_suffix("/.default").unwrap_or(scope)
}

impl Azure {
    pub fn new(client: reqwest::Client) -> Azure {
        let imds = env("AZURE_POD_IDENTITY_AUTHORITY_HOST").unwrap_or_else(|| IMDS.into());
        Azure { client, cached: tokio::sync::Mutex::new(None), imds }
    }

    pub fn with_imds(mut self, imds: &str) -> Azure {
        self.imds = imds.into();
        self
    }

    pub async fn token(&self) -> Result<String, String> {
        let mut cached = self.cached.lock().await;
        if let Some((token, expires)) = cached.as_ref() {
            if expires.is_none_or(|at| at.saturating_duration_since(Instant::now()) > Duration::from_secs(300)) {
                return Ok(token.clone());
            }
        }
        let token = self.chain_token().await.map_err(|message| format!("Failed to get token from azureADTokenProvider: {message}"))?;
        *cached = Some(token.clone());
        Ok(token.0)
    }

    async fn chain_token(&self) -> Result<Token, String> {
        let mut missing = Vec::new();
        for kind in chain()? {
            let outcome = match kind {
                Kind::Environment => self.environment().await,
                Kind::Workload => match self.workload().await {
                    // Unconfigured: its constructor threw, so it was skipped.
                    Err(Failure::Unavailable(message)) if message.is_empty() => continue,
                    other => other,
                },
                Kind::Managed => self.managed().await,
                Kind::Cli => cli().await,
                Kind::PowerShell => powershell().await,
                Kind::DeveloperCli => developer_cli().await,
            };
            match outcome {
                Ok(token) => return Ok(token),
                Err(Failure::Unavailable(message)) => missing.push(format!("CredentialUnavailableError: {message}")),
                Err(Failure::Failed(message)) => return Err(message),
            }
        }
        if missing.is_empty() {
            return Err("Failed to retrieve a valid token".into());
        }
        Err(format!("ChainedTokenCredential authentication failed.\n{}", missing.join("\n")))
    }

    async fn tenant_token(&self, tenant: &str, form: &[(&str, &str)]) -> Result<Token, String> {
        let authority = env("AZURE_AUTHORITY_HOST").unwrap_or_else(|| AUTHORITY.into());
        let url = format!("{}/{tenant}/oauth2/v2.0/token", authority.trim_end_matches('/'));
        let response = self.client.post(&url).form(form).send().await.map_err(|error| super::upstream::fetch_error(&error))?;
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if status >= 300 {
            let error = body.get("error").and_then(Value::as_str).unwrap_or("unknown_error");
            let description = body.get("error_description").and_then(Value::as_str).unwrap_or("");
            return Err(format!("{error}: {description}"));
        }
        let token = body.get("access_token").and_then(Value::as_str).ok_or("Response had no \"accessToken\" property.")?.to_string();
        let expires = body.get("expires_in").and_then(|value| value.as_f64().or_else(|| value.as_str().and_then(|text| text.parse().ok()))).map(|seconds| Instant::now() + Duration::from_secs_f64(seconds));
        Ok((token, expires))
    }

    async fn environment(&self) -> Result<Token, Failure> {
        let (tenant, client) = (env("AZURE_TENANT_ID"), env("AZURE_CLIENT_ID"));
        let (Some(tenant), Some(client)) = (tenant, client) else {
            return Err(unavailable("EnvironmentCredential is unavailable. No underlying credential could be used. To troubleshoot, visit https://aka.ms/azsdk/js/identity/environmentcredential/troubleshoot."));
        };
        let outcome = if let Some(secret) = env("AZURE_CLIENT_SECRET") {
            self.tenant_token(&tenant, &[("client_id", &client), ("scope", SCOPE), ("client_secret", &secret), ("grant_type", "client_credentials")]).await
        } else if let Some(path) = env("AZURE_CLIENT_CERTIFICATE_PATH") {
            match certificate_assertion(&path, &client, &tenant) {
                Ok(assertion) => {
                    self.tenant_token(&tenant, &[("client_id", &client), ("scope", SCOPE), ("client_assertion", &assertion), ("client_assertion_type", "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"), ("grant_type", "client_credentials")]).await
                }
                Err(message) => Err(message),
            }
        } else if let (Some(user), Some(password)) = (env("AZURE_USERNAME"), env("AZURE_PASSWORD")) {
            self.tenant_token(&tenant, &[("client_id", &client), ("scope", &format!("{SCOPE} openid profile offline_access")), ("username", &user), ("password", &password), ("grant_type", "password")]).await
        } else {
            return Err(unavailable("EnvironmentCredential is unavailable. No underlying credential could be used. To troubleshoot, visit https://aka.ms/azsdk/js/identity/environmentcredential/troubleshoot."));
        };
        outcome.map_err(|message| {
            Failure::Failed(format!(
                "EnvironmentCredential authentication failed. To troubleshoot, visit https://aka.ms/azsdk/js/identity/environmentcredential/troubleshoot. Status code: 400\nMore details:\n{},",
                message.split("More details:").collect::<String>()
            ))
        })
    }

    async fn workload(&self) -> Result<Token, Failure> {
        let (Some(tenant), Some(client), Some(file)) = (env("AZURE_TENANT_ID"), env("AZURE_CLIENT_ID"), env("AZURE_FEDERATED_TOKEN_FILE")) else {
            return Err(unavailable(""));
        };
        let assertion = std::fs::read_to_string(&file).map_err(|error| Failure::Failed(super::node_error(&error, "open", &file)))?;
        self.tenant_token(&tenant, &[("client_id", &client), ("scope", SCOPE), ("client_assertion", assertion.trim()), ("client_assertion_type", "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"), ("grant_type", "client_credentials")])
            .await
            .map_err(|message| Failure::Failed(format!("WorkloadIdentityCredential: {message}")))
    }

    async fn managed(&self) -> Result<Token, Failure> {
        let client_id = env("AZURE_CLIENT_ID");
        let failed = |message: String| Failure::Unavailable(format!("ManagedIdentityCredential: Authentication failed. Message {message}"));
        let res = resource(SCOPE);
        let read = |body: Value| -> Result<Token, String> {
            let token = body.get("access_token").and_then(Value::as_str).ok_or("Response had no \"accessToken\" property.")?.to_string();
            let expires_on = body.get("expires_on").and_then(|value| value.as_f64().or_else(|| value.as_str().and_then(|text| text.parse().ok())));
            let expires = match expires_on {
                Some(at) => Some(Instant::now() + Duration::from_secs_f64((at - chrono::Utc::now().timestamp() as f64).max(0.0))),
                None => body.get("expires_in").and_then(|value| value.as_f64().or_else(|| value.as_str().and_then(|text| text.parse().ok()))).map(|seconds| Instant::now() + Duration::from_secs_f64(seconds)),
            };
            Ok((token, expires))
        };
        let send = |request: reqwest::RequestBuilder| async move {
            let response = request.send().await.map_err(|error| super::upstream::fetch_error(&error))?;
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if status >= 300 {
                let message = body.get("error_description").or_else(|| body.get("message")).and_then(Value::as_str).map(str::to_string).unwrap_or(text);
                return Err(message);
            }
            Ok(body)
        };
        if let (Some(endpoint), Some(header)) = (env("IDENTITY_ENDPOINT"), env("IDENTITY_HEADER")) {
            if env("IDENTITY_SERVER_THUMBPRINT").is_none() {
                let mut query = vec![("api-version", "2019-08-01".to_string()), ("resource", res.to_string())];
                if let Some(id) = &client_id {
                    query.push(("client_id", id.clone()));
                }
                let body = send(self.client.get(&endpoint).query(&query).header("X-IDENTITY-HEADER", header)).await.map_err(failed)?;
                return read(body).map_err(failed);
            }
        }
        if let (Some(endpoint), Some(_)) = (env("IDENTITY_ENDPOINT"), env("IMDS_ENDPOINT")) {
            let query = [("api-version", "2020-06-01"), ("resource", res)];
            let first = self.client.get(&endpoint).query(&query).header("Metadata", "true").send().await.map_err(|error| failed(super::upstream::fetch_error(&error)))?;
            let challenge = first.headers().get("www-authenticate").and_then(|value| value.to_str().ok()).and_then(|value| value.split("Basic realm=").nth(1)).map(str::to_string);
            let Some(path) = challenge else { return Err(failed("Did not receive a value from WWW-Authenticate header".into())) };
            let secret = std::fs::read_to_string(&path).map_err(|error| failed(super::node_error(&error, "open", &path)))?;
            let body = send(self.client.get(&endpoint).query(&query).header("Metadata", "true").header("Authorization", format!("Basic {secret}"))).await.map_err(failed)?;
            return read(body).map_err(failed);
        }
        if let Some(endpoint) = env("MSI_ENDPOINT") {
            let mut form = vec![("resource", res.to_string())];
            if let Some(id) = &client_id {
                form.push(("client_id", id.clone()));
            }
            let body = send(self.client.post(&endpoint).form(&form).header("Metadata", "true")).await.map_err(failed)?;
            return read(body).map_err(failed);
        }
        let url = format!("{}/metadata/identity/oauth2/token", self.imds.trim_end_matches('/'));
        if env("AZURE_POD_IDENTITY_AUTHORITY_HOST").is_none() {
            let probe = self.client.get(&url).header("Accept", "application/json").timeout(Duration::from_secs(1)).send().await;
            let available = match probe {
                Err(_) => false,
                Ok(response) => !(response.status().as_u16() == 403 && response.text().await.unwrap_or_default().contains("unreachable")),
            };
            if !available {
                return Err(failed("Attempted to use the IMDS endpoint, but it is not available.".into()));
            }
        }
        let mut query = vec![("api-version", "2018-02-01".to_string()), ("resource", res.to_string())];
        if let Some(id) = &client_id {
            query.push(("client_id", id.clone()));
        }
        let body = send(self.client.get(&url).query(&query).header("Metadata", "true")).await.map_err(failed)?;
        read(body).map_err(failed)
    }
}

async fn run(program: &str, args: &[&str], shell: bool) -> Result<(String, String, bool), std::io::Error> {
    let mut command = if shell {
        crate::platform::shell::node_shell_async(&std::iter::once(program).chain(args.iter().copied()).collect::<Vec<_>>().join(" "))
    } else {
        let mut command = crate::platform::command_async(program);
        command.args(args);
        command
    };
    let cwd = if cfg!(windows) {
        crate::runtime_env::var("SystemRoot").ok().filter(|root| !root.is_empty()).or_else(|| crate::runtime_env::var("SYSTEMROOT").ok().filter(|root| !root.is_empty())).unwrap_or_else(|| {
            crate::skills::debug_log_at("WARN", "AzureCliCredential => getToken() => WARNING: The SystemRoot environment variable is not set. This may cause issues when using the Azure CLI credential.");
            "C:\\Windows".to_string()
        })
    } else {
        "/bin".to_string()
    };
    command.current_dir(cwd).stdin(std::process::Stdio::null());
    let output = command.output().await?;
    Ok((String::from_utf8_lossy(&output.stdout).into_owned(), String::from_utf8_lossy(&output.stderr).into_owned(), output.status.success()))
}

fn timestamp(text: &str) -> Option<Instant> {
    let parsed = chrono::DateTime::parse_from_rfc3339(text).map(|at| at.with_timezone(&chrono::Utc)).or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").map(|at| at.and_utc())).ok()?;
    Some(Instant::now() + (parsed - chrono::Utc::now()).to_std().unwrap_or_default())
}

async fn cli() -> Result<Token, Failure> {
    let resource = resource(SCOPE);
    let mut args = vec!["account", "get-access-token", "--output", "json", "--resource", resource];
    let tenant = env("AZURE_TENANT_ID");
    if let Some(tenant) = &tenant {
        args.extend(["--tenant", tenant.as_str()]);
    }
    let (stdout, stderr, _) = run("az", &args, true).await.map_err(|error| unavailable(error.to_string()))?;
    static NOT_FOUND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new("az:(.*)not found").expect("static regex"));
    if NOT_FOUND.is_match(&stderr) || stderr.starts_with("'az' is not recognized") {
        return Err(unavailable("Azure CLI could not be found. Please visit https://aka.ms/azure-cli for installation instructions and then, once installed, authenticate to your Azure account using 'az login'."));
    }
    if stderr.contains("az login") && !stderr.contains("az login --scope") {
        return Err(unavailable("Please run 'az login' from a command prompt to authenticate before using this credential."));
    }
    let parsed: Value = match serde_json::from_str(&stdout) {
        Ok(parsed) => parsed,
        Err(error) => return Err(unavailable(if stderr.is_empty() { error.to_string() } else { stderr })),
    };
    let token = parsed.get("accessToken").and_then(Value::as_str).unwrap_or("").to_string();
    let expires = parsed
        .get("expires_on")
        .and_then(|value| value.as_i64().or_else(|| value.as_str().and_then(|text| text.parse().ok())))
        .map(|at| Instant::now() + Duration::from_secs((at - chrono::Utc::now().timestamp()).max(0) as u64))
        .or_else(|| parsed.get("expiresOn").and_then(Value::as_str).and_then(timestamp));
    match expires {
        Some(at) => Ok((token, Some(at))),
        None => Err(unavailable(format!("Unexpected response from Azure CLI when getting token. Expected \"expiresOn\" to be a RFC3339 date string. Got: \"{}\"", parsed.get("expiresOn").and_then(Value::as_str).unwrap_or("undefined")))),
    }
}

async fn powershell() -> Result<Token, Failure> {
    const TROUBLESHOOT: &str = "To troubleshoot, visit https://aka.ms/azsdk/js/identity/powershellcredential/troubleshoot.";
    if !run("pwsh", &["/?"], false).await.is_ok_and(|(_, stderr, ok)| ok && stderr.is_empty()) {
        return Err(unavailable(format!("Error: Unable to execute PowerShell. Ensure that it is installed in your system. {TROUBLESHOOT}")));
    }
    let tenant = env("AZURE_TENANT_ID").unwrap_or_default();
    let script = format!(
        "\n          $tenantId = \"{tenant}\"\n          $m = Import-Module Az.Accounts -MinimumVersion 2.2.0 -PassThru\n          $useSecureString = $m.Version -ge [version]'2.17.0'\n\n          $params = @{{\n            ResourceUrl = \"{}\"\n          }}\n\n          if ($tenantId.Length -gt 0) {{\n            $params[\"TenantId\"] = $tenantId\n          }}\n\n          if ($useSecureString) {{\n            $params[\"AsSecureString\"] = $true\n          }}\n\n          $token = Get-AzAccessToken @params\n\n          $result = New-Object -TypeName PSObject\n          $result | Add-Member -MemberType NoteProperty -Name ExpiresOn -Value $token.ExpiresOn\n          if ($useSecureString) {{\n            $result | Add-Member -MemberType NoteProperty -Name Token -Value (ConvertFrom-SecureString -AsPlainText $token.Token)\n          }} else {{\n            $result | Add-Member -MemberType NoteProperty -Name Token -Value $token.Token\n          }}\n\n          Write-Output (ConvertTo-Json $result)\n          ",
        resource(SCOPE)
    );
    let outcome = run("pwsh", &["-NoProfile", "-NonInteractive", "-Command", &script], false).await;
    let (stdout, stderr) = match outcome {
        Ok((stdout, stderr, _)) if stderr.is_empty() => (stdout, stderr),
        Ok((_, stderr, _)) => (String::new(), stderr),
        Err(error) => (String::new(), error.to_string()),
    };
    if !stderr.is_empty() {
        if stderr.contains("The specified module 'Az.Accounts' with version '2.2.0' was not loaded because no valid module file was found in any module directory") {
            return Err(unavailable("The 'Az.Account' module >= 2.2.0 is not installed. Install the Azure Az PowerShell module with: \"Install-Module -Name Az -Scope CurrentUser -Repository PSGallery -Force\"."));
        }
        if stderr.contains("Run Connect-AzAccount to login") {
            return Err(unavailable("Please run 'Connect-AzAccount' from PowerShell to authenticate before using this credential."));
        }
        return Err(unavailable(format!("Error: {stderr}. {TROUBLESHOOT}")));
    }
    static OBJECT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\{[^{}]*\}").expect("static regex"));
    for found in OBJECT.find_iter(&stdout) {
        if let Ok(parsed) = serde_json::from_str::<Value>(found.as_str()) {
            if let Some(token) = parsed.get("Token").and_then(Value::as_str).filter(|token| !token.is_empty()) {
                let expires = parsed.get("ExpiresOn").and_then(Value::as_str).and_then(timestamp);
                return Ok((token.to_string(), expires));
            }
        }
    }
    Err(unavailable(format!("Error: No access token found in the output. Received output: {stdout}. {TROUBLESHOOT}")))
}

async fn developer_cli() -> Result<Token, Failure> {
    let mut args = vec!["auth", "token", "--output", "json", "--scope", SCOPE];
    let tenant = env("AZURE_TENANT_ID");
    if let Some(tenant) = &tenant {
        args.extend(["--tenant-id", tenant.as_str()]);
    }
    let (stdout, stderr) = match run("azd", &args, false).await {
        Ok((stdout, stderr, _)) => (stdout, stderr),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(unavailable("Azure Developer CLI couldn't be found. To mitigate this issue, see the troubleshooting guidelines at https://aka.ms/azsdk/js/identity/azdevclicredential/troubleshoot."));
        }
        Err(error) => return Err(unavailable(error.to_string())),
    };
    static NOT_FOUND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new("azd:(.*)not found").expect("static regex"));
    if NOT_FOUND.is_match(&stderr) || stderr.starts_with("'azd' is not recognized") {
        return Err(unavailable("Azure Developer CLI couldn't be found. To mitigate this issue, see the troubleshooting guidelines at https://aka.ms/azsdk/js/identity/azdevclicredential/troubleshoot."));
    }
    if stderr.contains("not logged in, run `azd login` to login") || stderr.contains("not logged in, run `azd auth login` to login") {
        return Err(unavailable("Please run 'azd auth login' from a command prompt to authenticate before using this credential. For more information, see the troubleshooting guidelines at https://aka.ms/azsdk/js/identity/azdevclicredential/troubleshoot."));
    }
    match serde_json::from_str::<Value>(&stdout) {
        Ok(parsed) => Ok((parsed.get("token").and_then(Value::as_str).unwrap_or("").to_string(), parsed.get("expiresOn").and_then(Value::as_str).and_then(timestamp))),
        Err(error) => Err(unavailable(if stderr.is_empty() { error.to_string() } else { stderr })),
    }
}

fn certificate_assertion(path: &str, client: &str, tenant: &str) -> Result<String, String> {
    let pem = std::fs::read_to_string(path).map_err(|error| super::node_error(&error, "open", path))?;
    static CERTIFICATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(-+BEGIN CERTIFICATE-+)(\n\r?|\r\n?)([A-Za-z0-9+/\n\r]+=*)(\n\r?|\r\n?)(-+END CERTIFICATE-+)").expect("static regex"));
    let body = CERTIFICATE.captures(&pem).map(|captures| captures[3].replace(['\n', '\r'], "")).ok_or("The file at the specified path does not contain a PEM-encoded certificate.")?;
    let der = base64::engine::general_purpose::STANDARD.decode(body).map_err(|error| error.to_string())?;
    let thumbprint = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &der);
    let x5t = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(thumbprint.as_ref());
    let authority = env("AZURE_AUTHORITY_HOST").unwrap_or_else(|| AUTHORITY.into());
    let now = chrono::Utc::now().timestamp();
    let claims = json!({"aud": format!("{}/{tenant}/oauth2/v2.0/token", authority.trim_end_matches('/')), "iss": client, "sub": client, "jti": uuid::Uuid::new_v4().to_string(), "nbf": now, "exp": now + 600});
    static KEY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?s)-----BEGIN (?:RSA )?PRIVATE KEY-----.*?-----END (?:RSA )?PRIVATE KEY-----").expect("static regex"));
    let key = KEY.find(&pem).map(|found| found.as_str()).ok_or("The file at the specified path does not contain a PEM-encoded private key.")?;
    super::oidc::sign_rs256(&json!({"alg": "RS256", "typ": "JWT", "x5t": x5t}), &claims, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scope_names_the_cognitive_services_resource() {
        assert_eq!(resource(SCOPE), "https://cognitiveservices.azure.com");
    }
}
