use std::collections::BTreeMap;

const IDENTITY_HEADERS: [&str; 21] = [
    "host", "cookie", "forwarded", "x-real-ip", "x-client-ip", "true-client-ip", "client-ip", "cf-connecting-ip",
    "fastly-client-ip", "x-originating-ip", "x-remote-ip", "x-remote-addr", "x-cluster-client-ip", "connection",
    "upgrade", "transfer-encoding", "content-length", "te", "trailer", "expect", "via",
];
const IDENTITY_PREFIXES: [&str; 3] = ["x-forwarded-", "x-original-", "proxy-"];

pub(crate) fn routing_or_identity(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    IDENTITY_HEADERS.contains(&lower.as_str()) || IDENTITY_PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
}

fn token(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&byte))
}

pub(crate) fn sanitize(headers: &BTreeMap<String, String>, source: &str, operator_authored: bool) -> BTreeMap<String, String> {
    let mut kept = BTreeMap::new();
    for (name, value) in headers {
        let shown = name.escape_debug().to_string();
        if !token(name) || value.contains(['\r', '\n', '\0']) {
            crate::skills::debug_log_at("WARN", &format!("Dropping header \"{shown}\" for {source}: malformed name or value"));
            continue;
        }
        if !operator_authored && routing_or_identity(name) {
            crate::skills::debug_log_at(
                "WARN",
                &format!("Dropping header \"{shown}\" for {source}: request-routing/identity headers are not accepted from non-operator sources"),
            );
            continue;
        }
        kept.insert(name.clone(), value.clone());
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
    }

    #[test]
    fn a_declaration_may_not_name_where_a_request_came_from() {
        let declared = headers(&[
            ("Authorization", "Bearer t"),
            ("X-Forwarded-For", "10.0.0.1"),
            ("x-original-url", "/admin"),
            ("Proxy-Authorization", "x"),
            ("Host", "internal"),
            ("CF-Connecting-IP", "1.2.3.4"),
            ("Via", "1.1 hop"),
            ("X-Team", "red"),
        ]);
        let kept = sanitize(&declared, "plugin demo", false);
        assert_eq!(kept.keys().map(String::as_str).collect::<Vec<_>>(), ["Authorization", "X-Team"]);
    }

    #[test]
    fn the_operator_may_send_them_but_nobody_may_send_a_malformed_one() {
        let declared = headers(&[("X-Forwarded-For", "10.0.0.1"), ("Bad Name", "v"), ("X-Ok", "line\nbreak"), ("X-Fine", "v")]);
        let kept = sanitize(&declared, "plugin demo", true);
        assert_eq!(kept.keys().map(String::as_str).collect::<Vec<_>>(), ["X-Fine", "X-Forwarded-For"]);
    }
}
