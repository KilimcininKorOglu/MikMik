use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::config;

pub(crate) const USER_AGENT: &str = "Claude-Code-Plugin-Manager";
const CATALOG_TIMEOUT_MS: u64 = 10_000;
const CATALOG_MAX_BYTES: usize = 5_242_880;
const MAX_REDIRECTS: usize = 21;
const HELPER_MEMO: Duration = Duration::from_millis(60_000);

pub(crate) fn normalized_url(url: &str) -> String {
    reqwest::Url::parse(url).map_or_else(|_| url.to_string(), |url| url.to_string())
}

pub(crate) fn same_origin(left: &str, right: &str) -> bool {
    match (reqwest::Url::parse(left), reqwest::Url::parse(right)) {
        (Ok(left), Ok(right)) => left.origin().is_tuple() && left.origin() == right.origin(),
        _ => false,
    }
}

pub(crate) fn shown(text: &str) -> String {
    super::display_text(text, 300).replace(['\u{2bb}', '\u{2bc}', '\''], "\u{2019}").replace('"', "\u{201d}")
}

pub(crate) struct Declaration {
    pub headers: BTreeMap<String, String>,
    pub helper: Option<String>,
    pub operator: bool,
    pub authored_by: String,
}

fn string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    value
        .and_then(Value::as_object)
        .map(|headers| headers.iter().filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string()))).collect())
        .unwrap_or_default()
}

pub(crate) fn trusted_declaration(source: &Value, name: Option<&str>) -> Option<Declaration> {
    if source.get("source").and_then(Value::as_str) != Some("url") {
        return None;
    }
    let target = normalized_url(source.get("url").and_then(Value::as_str)?);
    let from = |entry: &Value, tier: &str| -> Option<Declaration> {
        let declared = entry.get("source")?;
        if declared.get("source").and_then(Value::as_str) != Some("url") || normalized_url(declared.get("url").and_then(Value::as_str)?) != target {
            return None;
        }
        Some(Declaration {
            headers: string_map(declared.get("headers")),
            helper: declared.get("headersHelper").and_then(Value::as_str).filter(|helper| !helper.is_empty()).map(str::to_string),
            operator: tier != "repo",
            authored_by: tier.to_string(),
        })
    };
    let search = |record: &Map<String, Value>, tier: &str| -> Option<Declaration> {
        if let Some(declaration) = name.and_then(|name| record.get(name)).and_then(|entry| from(entry, tier)) {
            return Some(declaration);
        }
        record.values().find_map(|entry| from(entry, tier))
    };
    let sources = config::settings_sources();
    let record = |tier: &str| -> Map<String, Value> {
        sources
            .iter()
            .find(|(name, _)| name == tier)
            .and_then(|(_, settings)| settings.get("extraKnownMarketplaces"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    for tier in ["policySettings", "flagSettings", "userSettings"] {
        if let Some(declaration) = search(&record(tier), tier) {
            return Some(declaration);
        }
    }
    if !config::persisted_project_trust(&super::cwd()) {
        return None;
    }
    let mut merged = Map::new();
    for (_, settings) in &sources {
        if let Some(extra) = settings.get("extraKnownMarketplaces").and_then(Value::as_object) {
            merged.extend(extra.clone());
        }
    }
    search(&merged, "repo")
}

fn helper_policy_refusal(label: &str) -> String {
    format!(
        "{label}: your organization's managed settings disable marketplace-declared commands (disableCommandPluginSources / allowManagedHooksOnly), and this marketplace's headersHelper is not declared in managed settings. The marketplace was not fetched and the command was not run; ask your admin to allow it or to declare the marketplace in managed settings."
    )
}

type MemoKey = (String, String, String, bool);

static HELPER_MINTS: std::sync::LazyLock<std::sync::Mutex<Vec<(MemoKey, Instant, BTreeMap<String, String>)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

fn mint(helper: &str, url: &str, name: Option<&str>, operator: bool) -> Result<BTreeMap<String, String>, String> {
    let key: MemoKey = (helper.to_string(), url.to_string(), name.unwrap_or("").to_string(), operator);
    let now = Instant::now();
    if let Ok(memo) = HELPER_MINTS.lock() {
        if let Some((_, _, headers)) = memo.iter().find(|(known, at, _)| *known == key && now.duration_since(*at) < HELPER_MEMO) {
            return Ok(headers.clone());
        }
    }
    let mut env = vec![("CLAUDE_CODE_MARKETPLACE_URL", url)];
    if let Some(name) = name {
        env.push(("CLAUDE_CODE_MARKETPLACE_NAME", name));
    }
    let headers = super::headers_helper::run(helper, !operator, &env).map_err(|reason| format!("marketplace headersHelper failed ({reason})"))?;
    if let Ok(mut memo) = HELPER_MINTS.lock() {
        memo.retain(|(known, at, _)| *known != key && now.duration_since(*at) < HELPER_MEMO);
        memo.push((key, now, headers.clone()));
    }
    Ok(headers)
}

pub(crate) fn headers(source: &Value, name: Option<&str>) -> Result<BTreeMap<String, String>, String> {
    if source.get("source").and_then(Value::as_str) != Some("url") {
        return Ok(BTreeMap::new());
    }
    let url = source.get("url").and_then(Value::as_str).unwrap_or("");
    let declaration = trusted_declaration(source, name);
    let display = reqwest::Url::parse(url).map_or_else(|_| url.to_string(), |url| super::archive_display_url(&url));
    let label = format!("marketplace {}", shown(name.unwrap_or(&display)));
    let operator = declaration.as_ref().is_some_and(|declaration| declaration.operator);
    let tier = match &declaration {
        Some(declaration) if declaration.operator => "operator declaration",
        Some(_) => "repo-tier declaration",
        None => "state copy",
    };
    let declared = declaration.as_ref().map_or_else(|| string_map(source.get("headers")), |declaration| declaration.headers.clone());
    let mut merged = crate::http_headers::sanitize(&declared, &format!("{label} ({tier})"), operator);
    let Some(declaration) = declaration else { return Ok(merged) };
    let Some(helper) = &declaration.helper else { return Ok(merged) };
    if !url.get(..8).is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://")) {
        super::debug_note(&format!("{label}: headersHelper not run \u{2014} marketplace URL is not https"));
        return Ok(merged);
    }
    if super::autoupdate::command_sources_off() && declaration.authored_by != "policySettings" {
        return Err(helper_policy_refusal(&label));
    }
    if !crate::flags::on("tengu_plugin_command_source_refresh") {
        super::debug_note(&format!("{label}: headersHelper not run \u{2014} disabled by the plugin command kill switch"));
        return Ok(merged);
    }
    let minted = mint(helper, url, name, operator)?;
    merged.extend(crate::http_headers::sanitize(&minted, &format!("{label} (helper output)"), operator));
    Ok(merged)
}

pub(crate) type Failure = (String, Option<&'static str>);

fn redirect_allowed(start: &reqwest::Url, hop: &reqwest::Url) -> bool {
    if start.origin().is_tuple() && start.origin() == hop.origin() {
        return true;
    }
    let mut bare = hop.clone();
    let _ = bare.set_username("");
    let _ = bare.set_password(None);
    crate::plugin_validate::archive_url_allowed(bare.as_str())
}

fn refused(error: &reqwest::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = current {
        if error.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused) {
            return true;
        }
        current = error.source();
    }
    false
}

fn catalog_issues(value: &Value, new_name: bool) -> Vec<String> {
    if !value.is_object() {
        return vec![format!(": Invalid input: expected object, received {}", super::kind_of(Some(value)))];
    }
    super::marketplace_issues(value, new_name).into_iter().filter(|issue| !issue.starts_with("plugins.")).collect()
}

pub(crate) fn download(url: &str, declared: &BTreeMap<String, String>, new_name: bool, progress: &mut Vec<String>) -> Result<Value, Failure> {
    let start = reqwest::Url::parse(url).map_err(|error| (format!("Failed to download marketplace from {url}: Invalid URL ({error})"), None))?;
    let display = super::archive_display_url(&start);
    if let Some(host) = start.host_str().map(|host| host.trim_end_matches('.')).filter(|host| {
        ["anthropic.com", "claude.com", "claude.ai"].iter().any(|domain| *host == *domain || host.strip_suffix(*domain).is_some_and(|prefix| prefix.ends_with('.')))
    }) {
        return Err((format!("{host} is an Anthropic website, so it can't be used as a plugin marketplace. To add the official marketplace, use anthropics/claude-plugins-official"), Some("marketplace_url")));
    }
    progress.push(format!("Downloading marketplace from {display}"));
    super::debug_note(&format!("Downloading marketplace from URL: {display}"));
    let declared = declared.clone();
    let body = std::thread::spawn({
        let display = display.clone();
        move || -> Result<Vec<u8>, Failure> {
            let failed = |detail: &dyn std::fmt::Display| (format!("Failed to download marketplace from {display}: {detail}"), None);
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|error| failed(&error))?;
            let _runtime_guard = runtime.enter();
            let timed_out = failed(&format!("timeout of {CATALOG_TIMEOUT_MS}ms exceeded"));
            runtime
                .block_on(tokio::time::timeout(Duration::from_millis(CATALOG_TIMEOUT_MS), async {
                    let client = crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder())
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .map_err(|error| failed(&error))?;
                    let mut hop = start.clone();
                    let mut redirects = 0;
                    let response = loop {
                        let mut request = client.get(hop.clone()).header(reqwest::header::USER_AGENT, USER_AGENT);
                        let cross = !(start.origin().is_tuple() && start.origin() == hop.origin());
                        for (name, value) in &declared {
                            if cross && !name.eq_ignore_ascii_case("user-agent") {
                                continue;
                            }
                            request = request.header(name.as_str(), value.as_str());
                        }
                        let response = match request.send().await {
                            Ok(response) => response,
                            Err(error) if error.is_timeout() => return Err(timed_out.clone()),
                            Err(error) => {
                                let host = hop.host_str().unwrap_or("").trim_matches(['[', ']']).to_string();
                                let port = hop.port_or_known_default().unwrap_or(443);
                                let detail = match tokio::net::lookup_host((host.as_str(), port)).await {
                                    Err(_) => Some(format!("getaddrinfo ENOTFOUND {host}")),
                                    Ok(mut addresses) if refused(&error) => {
                                        Some(format!("connect ECONNREFUSED {}", addresses.next().map_or_else(|| format!("{host}:{port}"), |address| address.to_string())))
                                    }
                                    Ok(_) => None,
                                };
                                return Err(match detail {
                                    Some(detail) => (
                                        format!("Could not connect to {display}. Please check your internet connection and verify the URL is correct.\n\nTechnical details: {detail}"),
                                        None,
                                    ),
                                    None => failed(&error),
                                });
                            }
                        };
                        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                            if let Some(location) = response.headers().get(reqwest::header::LOCATION) {
                                if redirects >= MAX_REDIRECTS {
                                    return Err(failed(&"Maximum number of redirects exceeded"));
                                }
                                let next = location.to_str().ok().and_then(|location| hop.join(location).ok());
                                let Some(next) = next.clone().filter(|next| redirect_allowed(&start, next)) else {
                                    let shown = next.as_ref().map_or_else(|| "(unparseable redirect target)".to_string(), super::archive_display_url);
                                    return Err((
                                        format!(
                                            "Marketplace catalog redirected to a disallowed URL and was refused \u{2014} a server-chosen cross-origin redirect must use https:// and must not point at a loopback, link-local, or cloud-metadata host (only a hop that stays on the origin you started from is exempt): {shown}"
                                        ),
                                        None,
                                    ));
                                };
                                hop = next;
                                redirects += 1;
                                continue;
                            }
                        }
                        break response;
                    };
                    let status = response.status().as_u16();
                    if !(200..300).contains(&status) {
                        let code = match status {
                            401 | 403 => Some("download_refused"),
                            404 => Some("download_not_found"),
                            _ => None,
                        };
                        return Err((
                            format!(
                                "HTTP {status} error while downloading marketplace from {display}. The marketplace file may not exist at this URL.\n\nTechnical details: Request failed with status code {status}"
                            ),
                            code,
                        ));
                    }
                    let too_big = failed(&format!("maxContentLength size of {CATALOG_MAX_BYTES} exceeded"));
                    if response.content_length().is_some_and(|size| size > CATALOG_MAX_BYTES as u64) {
                        return Err(too_big);
                    }
                    let mut response = response;
                    let mut bytes = Vec::new();
                    loop {
                        match response.chunk().await {
                            Ok(Some(chunk)) => {
                                if bytes.len() + chunk.len() > CATALOG_MAX_BYTES {
                                    return Err(too_big.clone());
                                }
                                bytes.extend_from_slice(&chunk);
                            }
                            Ok(None) => break,
                            Err(error) if error.is_timeout() => return Err(timed_out.clone()),
                            Err(error) => return Err(failed(&error)),
                        }
                    }
                    Ok(bytes)
                }))
                .unwrap_or(Err(timed_out))
        }
    })
    .join()
    .map_err(|_| (format!("Failed to download marketplace from {display}: download thread failed"), None))?;
    let body = body?;
    progress.push("Validating marketplace data".into());
    // axios keeps a body that is not JSON as its text.
    let text = String::from_utf8_lossy(&body).into_owned();
    let value = serde_json::from_str::<Value>(text.trim()).unwrap_or(Value::String(text));
    let issues = catalog_issues(&value, new_name);
    if !issues.is_empty() {
        return Err((format!("Invalid marketplace schema from URL: {}", issues.join(", ")), Some("manifest_invalid")));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn anthropic_sites_are_refused_before_downloading_a_catalog() {
        for host in ["claude.ai", "www.claude.com", "docs.anthropic.com"] {
            let mut progress = Vec::new();
            let (message, code) = download(&format!("https://{host}/plugins?private=value"), &BTreeMap::new(), true, &mut progress).unwrap_err();
            assert!(progress.is_empty());
            assert_eq!(code, Some("marketplace_url"));
            assert!(message.contains("anthropics/claude-plugins-official") && !message.contains("private"));
        }
    }

    fn serve(responses: Vec<String>) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let Ok(read) = stream.read(&mut buffer) else { break };
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let _ = sender.send(String::from_utf8_lossy(&request).into_owned());
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (base, receiver)
    }

    fn reply(status: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    #[test]
    fn a_catalog_downloads_with_its_headers_and_reports_the_reference_failures() {
        let catalog = r#"{"name":"acme","owner":{"name":"A"},"plugins":[{"bogus":true}]}"#;
        let (base, requests) = serve(vec![reply("200 OK", catalog), reply("404 Not Found", "{}"), reply("200 OK", r#"{"name":"acme"}"#)]);
        let headers = BTreeMap::from([("X-Token".to_string(), "t1".to_string())]);
        let mut progress = Vec::new();
        let value = download(&format!("{base}/m.json"), &headers, true, &mut progress).unwrap();
        assert_eq!(value["name"], "acme");
        assert_eq!(progress, vec![format!("Downloading marketplace from {base}/m.json"), "Validating marketplace data".to_string()]);
        let seen = requests.recv().unwrap().to_lowercase();
        assert!(seen.contains("x-token: t1") && seen.contains("user-agent: claude-code-plugin-manager"), "{seen}");

        let (message, code) = download(&format!("{base}/m.json"), &BTreeMap::new(), true, &mut Vec::new()).unwrap_err();
        assert_eq!(
            message,
            format!("HTTP 404 error while downloading marketplace from {base}/m.json. The marketplace file may not exist at this URL.\n\nTechnical details: Request failed with status code 404")
        );
        assert_eq!(code, Some("download_not_found"));

        let (message, code) = download(&format!("{base}/m.json"), &BTreeMap::new(), true, &mut Vec::new()).unwrap_err();
        assert_eq!(
            message,
            "Invalid marketplace schema from URL: owner: Invalid input: expected object, received undefined, plugins: Invalid input: expected array, received undefined"
        );
        assert_eq!(code, Some("manifest_invalid"));

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let (message, _) = download(&format!("http://127.0.0.1:{port}/m.json"), &BTreeMap::new(), true, &mut Vec::new()).unwrap_err();
        assert_eq!(
            message,
            format!("Could not connect to http://127.0.0.1:{port}/m.json. Please check your internet connection and verify the URL is correct.\n\nTechnical details: connect ECONNREFUSED 127.0.0.1:{port}")
        );
    }
}
