//! Signed AWS requests outside of a model call, and `sts:AssumeRole`.

use super::Creds;

#[derive(Debug, Clone)]
pub struct AwsError {
    pub name: String,
    pub message: String,
    pub status: Option<u16>,
}

pub fn fetch_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "The operation timed out.".into()
    } else if error.is_connect() {
        format!("Unable to connect. Is the computer able to access the url? ({})", error.url().map(|url| url.as_str()).unwrap_or(""))
    } else {
        error.to_string()
    }
}

pub fn xml_field(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&format!("</{tag}>"))? + start;
    Some(text[start..end].replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&"))
}

pub fn signed_headers(creds: &Creds, region: &str, service: &str, url: &str, headers: &[(String, String)], payload: &[u8]) -> Result<Vec<(String, String)>, String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let mut signed: Vec<(String, String)> = headers.iter().map(|(name, value)| (name.to_lowercase(), value.clone())).collect();
    signed.push(("host".into(), super::host_of(&parsed)));
    let path = format!("{}{}", parsed.path(), parsed.query().map(|query| format!("?{query}")).unwrap_or_default());
    let (authorization, date) = super::sign(creds, region, service, "POST", &path, &signed, payload);
    let mut out = vec![("x-amz-date".to_string(), date), ("x-amz-content-sha256".to_string(), super::payload_hash(payload))];
    if let Some(token) = &creds.session_token {
        out.push(("x-amz-security-token".into(), token.clone()));
    }
    out.push(("authorization".into(), authorization));
    Ok(out)
}

pub async fn assume_role(
    client: &reqwest::Client,
    endpoint: &str,
    region: &str,
    source: &Creds,
    role_arn: &str,
    name: &str,
    external_id: Option<&str>,
) -> Result<(Creds, chrono::DateTime<chrono::Utc>), AwsError> {
    let mut form = reqwest::Url::parse("http://localhost/").expect("static URL");
    {
        let mut pairs = form.query_pairs_mut();
        pairs.append_pair("Action", "AssumeRole").append_pair("Version", "2011-06-15").append_pair("RoleArn", role_arn).append_pair("RoleSessionName", name);
        if let Some(external) = external_id {
            pairs.append_pair("ExternalId", external);
        }
    }
    let payload = form.query().unwrap_or("").as_bytes().to_vec();
    let url = format!("{}/", endpoint.trim_end_matches('/'));
    let headers = vec![("content-type".to_string(), "application/x-www-form-urlencoded".to_string())];
    let signed = signed_headers(source, region, "sts", &url, &headers, &payload).map_err(|message| AwsError { name: "Error".into(), message, status: None })?;
    let mut request = client.post(&url).body(payload);
    for (name, value) in headers.iter().chain(signed.iter()) {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.send().await.map_err(|error| AwsError { name: if error.is_timeout() { "TimeoutError".into() } else { "Error".into() }, message: fetch_error(&error), status: None })?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    if status >= 300 {
        return Err(AwsError {
            name: xml_field(&text, "Code").unwrap_or_else(|| "Unknown".into()),
            message: xml_field(&text, "Message").unwrap_or_else(|| format!("UnknownError: {status}")),
            status: Some(status),
        });
    }
    let field = |tag: &str| xml_field(&text, tag).ok_or_else(|| AwsError { name: "Error".into(), message: format!("STS AssumeRole answer had no {tag}"), status: Some(status) });
    let creds = Creds { access_key: field("AccessKeyId")?, secret_key: field("SecretAccessKey")?, session_token: Some(field("SessionToken")?) };
    let expires = chrono::DateTime::parse_from_rfc3339(&field("Expiration")?).map(|at| at.with_timezone(&chrono::Utc)).unwrap_or_else(|_| chrono::Utc::now());
    Ok((creds, expires))
}
