fn masked(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut parsed) if parsed.host_str().is_some() => {
            if parsed.username().is_empty() && parsed.password().is_none() {
                return url.to_string();
            }
            let _ = parsed.set_username("***");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        _ => url.to_string(),
    }
}

pub(crate) fn rows() -> Vec<(&'static str, String)> {
    let Some(auth) = super::held() else { return Vec::new() };
    let mut rows = vec![("Gateway URL", masked(&auth.url))];
    if let Some(email) = auth.email.as_ref().filter(|email| !email.is_empty()) {
        if crate::config::env_flag("IS_DEMO") != Some(true) {
            rows.push(("Gateway account", email.clone()));
        }
    }
    rows
}
