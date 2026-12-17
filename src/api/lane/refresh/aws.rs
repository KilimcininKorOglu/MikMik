//! Network-backed providers used after the Bedrock lane's static credential check.
use http::Method;
use reqwest::Url;
use crate::onboarding::aws_http::metadata;
use serde_json::Value;

use super::{Creds, Exported};
use super::super::env;

const IMDS: &str = "http://169.254.169.254";
const IMDS_V6: &str = "http://[fd00:ec2::254]";
const ROLE_PATH: &str = "/latest/meta-data/iam/security-credentials/";

pub(crate) static AWS_SOURCE_WARNING: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

pub(super) fn warn_conflicting_sources() {
    if ["AWS_PROFILE", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"].iter().all(|name| crate::runtime_env::var_os(name).is_some_and(|v| !v.is_empty())) {
        AWS_SOURCE_WARNING.get_or_init(|| {
            let warning = concat!(
                "@aws-sdk/credential-provider-node - defaultProvider::fromEnv WARNING:\n",
                "    Multiple credential sources detected: \n",
                "    Both AWS_PROFILE and the pair AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY static credentials are set.\n",
                "    This SDK will proceed with the AWS_PROFILE value.\n",
                "    \n",
                "    However, a future version may change this behavior to prefer the ENV static credentials.\n",
                "    Please ensure that your environment only sets either the AWS_PROFILE or the\n",
                "    AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY pair.\n",
            );
            eprintln!("{warning}");
            warning
        });
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn expiration(value: &Value, key: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text(value, key)?).ok().map(|t| t.timestamp_millis())
}

fn credentials(value: &Value, token: &str) -> Option<Exported> {
    let expires_at_ms = expiration(value, "Expiration");
    if value.get("Expiration").is_some() && expires_at_ms.is_none_or(|time| time <= chrono::Utc::now().timestamp_millis()) {
        return None;
    }
    Some(Exported {
        creds: Creds {
            access_key: text(value, "AccessKeyId")?.into(),
            secret_key: text(value, "SecretAccessKey")?.into(),
            session_token: text(value, token).map(str::to_owned),
        },
        expires_at_ms,
    })
}

async fn get(url: &Url, token: Option<&str>) -> Option<String> {
    let headers = token.map(|value| vec![("x-aws-ec2-metadata-token".into(), value.to_owned())]).unwrap_or_default();
    let reply = metadata(Method::GET, url, headers).await?;
    (reply.status == 200).then_some(reply.body)
}

async fn instance(endpoint: &str, v1_disabled: bool) -> Option<Exported> {
    let base = Url::parse(endpoint).ok()?;
    if !matches!(base.scheme(), "http" | "https") || !base.username().is_empty() || base.password().is_some() {
        return None;
    }
    let headers = vec![("x-aws-ec2-metadata-token-ttl-seconds".into(), "21600".into())];
    let token = match metadata(Method::PUT, &base.join("/latest/api/token").ok()?, headers).await {
        Some(response) if response.status == 200 => Some(response.body),
        Some(response) if response.status == 400 => return None,
        _ if v1_disabled => return None,
        _ => None,
    };
    let mut url = base.join(ROLE_PATH).ok()?;
    let role = get(&url, token.as_deref()).await?;
    let role = role.trim();
    if role.is_empty() || !role.bytes().all(|c| c.is_ascii_alphanumeric() || b"_+=,.@-".contains(&c)) {
        return None;
    }
    url.path_segments_mut().ok()?.pop_if_empty().push(role);
    let data = serde_json::from_str(&get(&url, token.as_deref()).await?).ok()?;
    credentials(&data, "Token")
}

async fn container(url: Url) -> Option<Exported> {
    if !url.username().is_empty() || url.password().is_some() || !(url.scheme() == "https" || url.scheme() == "http" && matches!(
        url.host_str()?, "localhost" | "127.0.0.1" | "[::1]" | "169.254.170.2" | "169.254.170.23" | "[fd00:ec2::23]"
    )) {
        return None;
    }
    let token = match env("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
        Some(path) => Some(std::fs::read_to_string(path).ok()?),
        None => env("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
    };
    // The HTTP provider retries three times one second apart. The SDK's
    // legacy ECS provider then makes a final request without another delay.
    for attempt in 0..5 {
        if (1..=3).contains(&attempt) {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        let headers = token.as_ref().map(|value| vec![("authorization".into(), value.trim().to_owned())]).unwrap_or_default();
        if let Some(reply) = metadata(Method::GET, &url, headers).await.filter(|reply| reply.status == 200) {
            let data = serde_json::from_str(&reply.body).ok()?;
            return credentials(&data, "Token");
        }
    }
    None
}

fn service_host(service: &str, region: &str) -> Option<String> {
    if region.is_empty() || !region.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-') {
        return None;
    }
    let suffix = if region.starts_with("cn-") { "amazonaws.com.cn" } else { "amazonaws.com" };
    Some(format!("{service}.{region}.{suffix}"))
}

async fn sso<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Option<Exported> {
    let region = get("sso_region")?;
    let key = get("sso_session").or_else(|| get("sso_start_url"))?;
    let hash = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, key.as_bytes());
    let name: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let file = crate::platform::home_dir()?.join(".aws/sso/cache").join(format!("{name}.json"));
    let cached: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    if expiration(&cached, "expiresAt")? <= chrono::Utc::now().timestamp_millis() { return None; }
    let host = service_host("portal.sso", region)?;
    let client = super::sts_client(&host, &env)?;
    let answer: Value = client.get(format!("https://{host}/federation/credentials"))
        .query(&[("account_id", get("sso_account_id")?), ("role_name", get("sso_role_name")?)])
        .header("x-amz-sso_bearer_token", text(&cached, "accessToken")?)
        .send().await.ok()?.error_for_status().ok()?.json().await.ok()?;
    let role = answer.get("roleCredentials")?;
    Some(Exported {
        creds: Creds {
            access_key: text(role, "accessKeyId")?.into(), secret_key: text(role, "secretAccessKey")?.into(),
            session_token: Some(text(role, "sessionToken")?.into()),
        },
        expires_at_ms: Some(role.get("expiration")?.as_i64()?),
    })
}

async fn web_identity(path: &str, arn: &str, session: Option<&str>) -> Option<Exported> {
    let token = std::fs::read_to_string(path).ok()?;
    let region = super::super::aws_region();
    let host = service_host("sts", &region)?;
    let client = super::sts_client(&host, &env)?;
    let session = session.map(str::to_owned).unwrap_or_else(|| format!("aws-sdk-js-{}", chrono::Utc::now().timestamp_millis()));
    let response = client.post(format!("https://{host}/"))
        .form(&[("Action", "AssumeRoleWithWebIdentity"), ("Version", "2011-06-15"), ("RoleArn", arn),
            ("RoleSessionName", &session), ("WebIdentityToken", token.trim())])
        .send().await.ok()?.error_for_status().ok()?.text().await.ok()?;
    let field = |name| crate::gateway::aws::xml_field(&response, name);
    Some(Exported {
        creds: Creds { access_key: field("AccessKeyId")?, secret_key: field("SecretAccessKey")?, session_token: Some(field("SessionToken")?) },
        expires_at_ms: Some(chrono::DateTime::parse_from_rfc3339(&field("Expiration")?).ok()?.timestamp_millis()),
    })
}

async fn process(command: &str) -> Option<Exported> {
    // Profile files can be selected by settings. Never run their commands before trust.
    if !super::folder_trusted() || super::config_probe("credential_process") { return None; }
    let args = shlex::split(command)?;
    let (program, args) = args.split_first()?;
    let output = tokio::time::timeout(super::EXPORT_TIMEOUT, crate::platform::command_async(program)
        .args(args).stdin(std::process::Stdio::null()).kill_on_drop(true).output()).await.ok()?.ok()?;
    if !output.status.success() { return None; }
    let data: Value = serde_json::from_slice(&output.stdout).ok()?;
    if data.get("Version")?.as_u64()? != 1 { return None; }
    credentials(&data, "SessionToken")
}

pub(super) async fn resolve() -> Option<Exported> {
    let profile = env("AWS_PROFILE").unwrap_or_else(|| "default".into());
    let fields = crate::onboarding::provider::aws_profile(&profile);
    let get = |key: &str| fields.iter().rev().find(|(name, _)| name == key).map(|(_, v)| v.as_str());
    // A partial SSO profile is an error, not permission to use the machine role.
    if ["sso_session", "sso_start_url", "sso_region", "sso_account_id", "sso_role_name"]
        .iter().any(|key| get(key).is_some())
    {
        return sso(get).await;
    }
    if let Some(path) = get("web_identity_token_file") {
        return web_identity(path, get("role_arn")?, get("role_session_name")).await;
    }
    if get("role_arn").is_some() { return None; } // handled by assume_profile
    if let Some(command) = get("credential_process") {
        return process(command).await;
    }
    if let (Some(path), Some(arn)) = (env("AWS_WEB_IDENTITY_TOKEN_FILE"), env("AWS_ROLE_ARN")) {
        return web_identity(&path, &arn, env("AWS_ROLE_SESSION_NAME").as_deref()).await;
    }
    if let Some(path) = env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI") {
        if !path.starts_with('/') { return None; }
        return container(Url::parse(&format!("http://169.254.170.2{path}")).ok()?).await;
    }
    if let Some(url) = env("AWS_CONTAINER_CREDENTIALS_FULL_URI") {
        return container(Url::parse(&url).ok()?).await;
    }
    // The SDK treats even "0" as disabled; only the literal "false" opts back in.
    if env("AWS_EC2_METADATA_DISABLED").is_some_and(|s| s != "false") { return None; }
    let endpoint = env("AWS_EC2_METADATA_SERVICE_ENDPOINT").or_else(|| get("ec2_metadata_service_endpoint").map(str::to_owned));
    let mode = env("AWS_EC2_METADATA_SERVICE_ENDPOINT_MODE");
    let ipv6 = mode.as_deref().or_else(|| get("ec2_metadata_service_endpoint_mode")).is_some_and(|s| s.eq_ignore_ascii_case("ipv6"));
    let disabled = env("AWS_EC2_METADATA_V1_DISABLED");
    let v1_disabled = disabled.as_deref().or_else(|| get("ec2_metadata_v1_disabled")).is_some_and(|s| s != "false");
    instance(endpoint.as_deref().unwrap_or(if ipv6 { IMDS_V6 } else { IMDS }), v1_disabled).await
}
