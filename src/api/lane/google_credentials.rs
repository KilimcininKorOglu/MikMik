use std::path::PathBuf;

use reqwest::Url;
use serde_json::Value;

const HOSTS: &str = "CLAUDE_CODE_GOOGLE_CREDENTIAL_HOSTS";
const GOOGLE: &str = "googleapis.com";
const ADMIN: &str = "in the launch environment or this machine's managed settings";
const ZONE_PATH: &str = "/latest/meta-data/placement/availability-zone";

struct Policy {
    hosts: Vec<String>,
}

impl Policy {
    fn load() -> Self {
        let machine = crate::managed_settings::machine_settings();
        let hosts = machine.as_ref().and_then(|doc| doc.get("env"))
            .and_then(|env| env.get(HOSTS)).and_then(Value::as_str).map(str::to_owned)
            .or_else(|| crate::config::launch_env(HOSTS));
        Self::new(hosts.as_deref())
    }

    fn new(hosts: Option<&str>) -> Self {
        let hosts = hosts.unwrap_or_default().split(',').map(str::trim).filter(|host| !host.is_empty()).map(str::to_ascii_lowercase).collect();
        Self { hosts }
    }

    fn listed(&self, host: &str) -> bool {
        self.hosts.iter().any(|entry| entry == host)
    }

    fn validate(&self, doc: &Value) -> Result<(), String> {
        if doc.get("transporter").is_some() || doc.get("endpoints").is_some() {
            return Err("it sets transporter or endpoints, which a credential file has no use for".into());
        }
        let universe = match doc.get("universe_domain").or_else(|| doc.get("universeDomain")) {
            None => GOOGLE.to_owned(),
            Some(value) => value.as_str().unwrap_or_default().to_ascii_lowercase(),
        };
        if universe != GOOGLE && (universe.is_empty() || !self.listed(&format!("sts.{universe}"))) {
            return Err(format!("universe_domain must be googleapis.com, or a universe whose sts host an administrator lists in {HOSTS}, {ADMIN}, which trusts every host under that domain"));
        }
        for (field, service) in [
            ("token_url", "sts"), ("tokenUrl", "sts"), ("token_info_url", "sts"), ("token_uri", "oauth2"),
            ("service_account_impersonation_url", "iamcredentials"), ("serviceAccountImpersonationUrl", "iamcredentials"),
        ] {
            let Some(value) = doc.get(field) else { continue };
            let valid = value.as_str().filter(|text| {
                text.get(..8).is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
                    && !text.contains('\\') && !text.chars().any(char::is_control)
            }).and_then(|text| Url::parse(text).ok()).is_some_and(|url| {
                if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
                    return false;
                }
                let host = url.host_str().unwrap_or_default();
                let default = url.port().is_none() && (host == format!("{service}.{universe}")
                    || service == "sts" && host.strip_suffix(&format!("-sts.{universe}")).is_some_and(region)
                    || universe == GOOGLE && field == "token_uri" && host == "accounts.google.com");
                default || self.listed(&super::host_of(&url))
            });
            if !valid {
                return Err(format!("{field} must be an https address of Google's {service} service, or a host:port that an administrator lists in {HOSTS}, {ADMIN}"));
            }
        }
        for source in [doc.get("source_credentials"), doc.get("sourceCredentials")].into_iter().flatten() {
            self.validate(source)?;
        }
        for source in [doc.get("credential_source"), doc.get("credentialSource")].into_iter().flatten() {
            validate_source(source, cfg!(windows) && crate::sandbox::Policy::session().enabled)?;
        }
        Ok(())
    }
}

fn region(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn validate_source(source: &Value, windows_sandbox: bool) -> Result<(), String> {
    if source.get("executable").is_some() {
        return Err("credential_source.executable would run a program outside the sandbox, and something may have changed this file or that program".into());
    }
    if windows_sandbox && (source.get("file").is_some() || source.get("certificate").is_some()) {
        return Err("credential_source.file and credential_source.certificate aren't accepted on Windows while the sandbox is on, because a sandboxed command could point them at a network path".into());
    }
    for (name, path) in [
        ("credential_source.file", source.get("file")),
        ("certificate.certificate_config_location", source.pointer("/certificate/certificate_config_location")),
        ("certificate.trust_chain_path", source.pointer("/certificate/trust_chain_path")),
    ] {
        if let Some(path) = path {
            if !path.as_str().is_some_and(|path| !path.is_empty() && !path.replace('\\', "/").starts_with("//")) {
                return Err(format!("{name} must be a local path written as a string, not a network or device path"));
            }
        }
    }
    let aws = source.get("environment_id").and_then(Value::as_str).is_some_and(|id| id.starts_with("aws"));
    if aws && ["AWS_REGION", "AWS_DEFAULT_REGION"].into_iter().filter_map(|key| crate::runtime_env::var(key).ok()).any(|value| !value.is_empty() && !region(&value)) {
        return Err("AWS_REGION and AWS_DEFAULT_REGION must name an AWS region".into());
    }
    for field in ["url", "region_url", "imdsv2_session_token_url", "regional_cred_verification_url"] {
        let Some(value) = source.get(field) else { continue };
        let url = value.as_str().and_then(|text| Url::parse(text).ok());
        if field == "regional_cred_verification_url" {
            let Some(host) = value.as_str().and_then(|text| text.strip_prefix("https://"))
                .and_then(|tail| tail.strip_suffix("?Action=GetCallerIdentity&Version=2011-06-15")) else {
                return Err("credential_source.regional_cred_verification_url must read https://HOST?Action=GetCallerIdentity&Version=2011-06-15, where HOST is AWS's sts host in lower case, with nothing added".into());
            };
            if ![".amazonaws.com", ".amazonaws.com.cn", ".amazonaws.eu", ".api.aws"].into_iter().any(|suffix| {
                let Some(prefix) = host.strip_suffix(suffix) else { return false };
                let (service, location) = prefix.split_once('.').unwrap_or((prefix, "{region}"));
                matches!(service, "sts" | "sts-fips") && (location == "{region}" || region(location))
            }) {
                return Err("credential_source.regional_cred_verification_url must be an https address of AWS's sts service".into());
            }
        } else if aws || field != "url" {
            let Some(url) = url.filter(|url| url.scheme() == "http" && url.port().is_none()
                && matches!(url.host_str(), Some("169.254.169.254" | "[fd00:ec2::254]"))) else {
                return Err(format!("credential_source.{field} must be an http address of AWS's metadata service"));
            };
            if field == "region_url" && !url.path().ends_with(ZONE_PATH) {
                return Err(format!("credential_source.region_url must be the address on AWS's metadata service that ends in {ZONE_PATH}"));
            }
        } else if !url.is_some_and(|url| matches!(url.scheme(), "http" | "https")) {
            return Err("credential_source.url must be an http or https address".into());
        }
    }
    Ok(())
}

pub(crate) fn validate(doc: &Value) -> Result<(), String> {
    Policy::load().validate(doc)
}

// gcloud consumes the SDK's well-known ADC path. Also check an explicitly
// selected file, even when the two sources don't coincide.
pub(super) fn check_adc() -> Result<(), String> {
    let explicit = ["GOOGLE_APPLICATION_CREDENTIALS", "google_application_credentials"].into_iter()
        .find_map(|name| crate::runtime_env::var_os(name).filter(|value| !value.is_empty())).map(PathBuf::from);
    let dir = crate::runtime_env::var_os("CLOUDSDK_CONFIG").filter(|value| !value.is_empty()).map(PathBuf::from)
        .or_else(|| crate::runtime_env::var_os("APPDATA").filter(|_| cfg!(windows)).map(|base| PathBuf::from(base).join("gcloud")))
        .or_else(|| crate::platform::home_dir().map(|home| home.join(".config/gcloud")));
    let default = dir.map(|dir| dir.join("application_default_credentials.json"));
    let policy = Policy::load();
    for path in explicit.iter().chain(default.iter().filter(|path| Some(*path) != explicit.as_ref())) {
        let metadata = match path.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && Some(path) != explicit.as_ref() => continue,
            Err(_) => return Err("Unable to read the Google credential file".into()),
        };
        if !metadata.is_file() {
            return Err("Google credentials must be a regular file".into());
        }
        let bytes = std::fs::read(path).map_err(|_| "Unable to read the Google credential file")?;
        let doc: Value = serde_json::from_slice(&bytes).map_err(|_| "Invalid JSON in the Google credential file")?;
        policy.validate(&doc)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hosts_are_service_specific_https_and_exact_including_port() {
        let policy = Policy::new(Some(" STS.corp.example:8443, another.example"));
        for url in ["https://sts.googleapis.com/v1/token", "https://us-east1-sts.googleapis.com/v1/token", "https://sts.corp.example:8443/token", "https://another.example/token"] {
            policy.validate(&json!({"token_url": url})).unwrap();
        }
        for url in ["https://sts.googleapis.com.bad.example/", "https://bad.sts.googleapis.com/", "https://sts.googleapis.com:444", "http://sts.googleapis.com", "https://sts.corp.example", "https://sts.googleapis.com@bad.example", "https://oauth2.googleapis.com"] {
            assert!(policy.validate(&json!({"token_url": url})).is_err(), "{url}");
        }
    }

    #[test]
    fn impersonation_and_aws_verification_cannot_redirect_tokens() {
        let policy = Policy::new(None);
        for field in ["service_account_impersonation_url", "serviceAccountImpersonationUrl", "token_uri", "tokenUrl"] {
            assert!(policy.validate(&json!({(field): "https://unlisted.example/"})).is_err());
        }
        let source = |url: &str| json!({"credential_source": {"regional_cred_verification_url":url}});
        policy.validate(&source("https://sts.{region}.amazonaws.com?Action=GetCallerIdentity&Version=2011-06-15")).unwrap();
        assert!(policy.validate(&source("https://sts.amazonaws.com.bad.example?Action=GetCallerIdentity&Version=2011-06-15")).is_err());
        assert!(policy.validate(&source("https://sts.amazonaws.com?Action=Other")).is_err());
    }

    #[test]
    fn sandboxed_windows_rejects_even_local_file_and_certificate_sources() {
        for source in [json!({"file":"identity.txt"}), json!({"certificate":{"trust_chain_path":"chain.pem"}})] {
            validate_source(&source, false).unwrap();
            assert!(validate_source(&source, true).unwrap_err().contains("Windows"));
        }
        validate_source(&json!({"url":"https://identity.example/token"}), true).unwrap();
        assert!(validate_source(&json!({"file":r"\\server\share\identity.txt"}), false).is_err());
    }

    #[test]
    fn region_metadata_requires_both_the_metadata_host_and_the_zone_path() {
        let check = |url: &str| validate_source(&json!({"region_url":url}), false);
        check("http://169.254.169.254/latest/meta-data/placement/availability-zone").unwrap();
        assert!(check("http://unlisted.example/latest/meta-data/placement/availability-zone").is_err());
        assert!(check("http://169.254.169.254/latest/meta-data/other").unwrap_err().ends_with("/latest/meta-data/placement/availability-zone"));
    }

    #[test]
    fn nested_credentials_and_custom_universes_are_checked() {
        let doc = json!({"service_account_impersonation_url":"https://iamcredentials.googleapis.com/v1", "source_credentials":{"universe_domain":"test.example","token_url":"https://sts.test.example/v1/token"}});
        assert!(Policy::new(None).validate(&doc).is_err());
        Policy::new(Some("sts.test.example")).validate(&doc).unwrap();
    }

    #[test]
    fn trusting_a_token_service_does_not_trust_the_rest_of_the_file() {
        let policy = Policy::new(Some("tokens.example"));
        let mut doc = json!({"token_url":"https://tokens.example/exchange"});
        policy.validate(&doc).unwrap();
        doc["source_credentials"] = json!({"token_uri":"https://another.example/token"});
        assert!(policy.validate(&doc).is_err());
        doc["source_credentials"] = json!({"credential_source":{"executable":{"command":"unused"}}});
        assert!(policy.validate(&doc).is_err());
    }
}
