use base64::Engine;

use super::http::Response;

const SANS: &[u8] = include_bytes!("../../assets/artifact/geist400.woff2");
const SERIF: &[u8] = include_bytes!("../../assets/artifact/newsreader400.woff2");
const CHECKMARK: &str = include_str!("pages/checkmark.svg");
const BROKEN_LINK: &str = include_str!("pages/broken_link.svg");

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn faces() -> &'static str {
    static FACES: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let face = |family: &str, bytes: &[u8]| {
            format!(
                "@font-face{{font-family:\"{family}\";src:url(data:font/woff2;base64,{}) format(\"woff2\");font-weight:400;font-style:normal;font-display:swap}}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        };
        face("Geist", SANS) + &face("Newsreader", SERIF)
    });
    &FACES
}

const FRAME_CSS: &str = "*,*::before,*::after{box-sizing:border-box}\n:root{color-scheme:light dark;--bg:#f9f9f7;--card:#fcfcfb;--ink:#0b0b0b;--ink2:#52514e;--line:rgba(11,11,11,.1)}\n@media (prefers-color-scheme:dark){:root{--bg:#0b0b0b;--card:#151515;--ink:#f0efec;--ink2:#c3c2b7;--line:rgba(255,255,255,.1)}}\nhtml,body{margin:0;padding:0}\nbody{min-height:100vh;background:var(--bg);color:var(--ink);font:15px/1.5 \"Geist\",ui-sans-serif,-apple-system,BlinkMacSystemFont,\"Segoe UI\",Helvetica,Arial,sans-serif;-webkit-font-smoothing:antialiased;display:flex;align-items:center;justify-content:center;padding:48px 24px 14vh;text-align:center}\nmain{width:100%;max-width:480px}\n.pixelgram{display:block;margin:27px auto 12px;overflow:visible}\n@media (prefers-reduced-motion:reduce){.pixelgram .moving{display:none}.pixelgram .resting{display:inline}}\nh1{font-family:\"Newsreader\",ui-serif,Charter,\"Iowan Old Style\",Georgia,serif;font-weight:400;font-size:34px;line-height:1.15;margin:0 0 10px;text-wrap:balance}\n.sub{margin:0 auto;color:var(--ink2);max-width:44ch;text-wrap:pretty}\n.detail{margin-top:24px;background:var(--card);border:1px solid var(--line);border-radius:8px;padding:12px 14px;font:12.5px/1.55 \"Geist Mono\",ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;color:var(--ink2);text-align:left;overflow-wrap:anywhere}\n@media (max-width:520px){h1{font-size:27px}body{padding:32px 20px 14vh}}";

const DEVICE_CSS: &str = "\n:root{--err:#a63244}\n@media (prefers-color-scheme:dark){:root{--err:#f08c99}}\n.sub strong{display:block;margin:8px 0;color:var(--ink);font-weight:400;text-wrap:balance}\nform{position:relative;max-width:360px;margin:28px auto 0}\n.refused{position:absolute;top:100%;left:0;right:0;margin:12px 0 0;padding-bottom:24px;color:var(--err);text-wrap:pretty}\n.under{position:absolute;top:100%;left:0;right:0}\n.under .refused{position:static}\n.notice{padding:14px 0 32px;border-top:1px solid var(--line);font-size:13.5px;text-align:start;overflow-wrap:anywhere;text-wrap:pretty}\n.notice:first-child{margin-top:28px}\n.notice p{margin:0}\n.notice p+p{margin-top:2px;color:var(--ink2)}\n.code-input,.code-display{width:100%;overflow-wrap:anywhere;font:24px/1 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;letter-spacing:.25em;text-indent:.25em;text-align:center;padding:18px 16px;border:1px solid var(--line);border-radius:8px;background:var(--card);color:var(--ink);margin-bottom:12px}\n.code-input{border-color:var(--ink2);text-transform:uppercase;outline:none}\n.code-input:focus{border-color:#2A78D6;box-shadow:0 0 0 3px rgba(42,120,214,.18)}\nbutton.go{appearance:none;border:none;width:100%;background:var(--ink);color:var(--bg);font:inherit;padding:13px 20px;border-radius:8px;cursor:pointer}\nbutton.go:hover{opacity:.85}\nbutton.deny{appearance:none;border:1px solid var(--line);width:100%;background:none;color:var(--ink);font:inherit;padding:12px 20px;border-radius:8px;cursor:pointer;margin-top:8px}\nbutton.deny:hover{background:var(--card);border-color:var(--ink2)}\nbutton.go:focus-visible,button.deny:focus-visible{outline:2px solid #2A78D6;outline-offset:2px}\n@media (max-width:520px){.code-input,.code-display{font-size:22px}}";

fn frame(content: &str, css: &str, close_nonce: Option<&str>) -> String {
    let close = close_nonce.map(|nonce| format!("<script nonce=\"{nonce}\">setTimeout(function(){{try{{window.close()}}catch(e){{}}}},1500)</script>")).unwrap_or_default();
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Dario Code</title><style>{}\n{FRAME_CSS}{css}</style></head><body><main>{content}</main>{close}</body></html>",
        faces()
    )
}

fn page(content: &str, close_tab: bool, form_action: Option<&str>) -> Response {
    let nonce = close_tab.then(|| super::session::base64url(&super::session::random_bytes(16)));
    let action = match form_action {
        Some(origins) => format!("'self' {origins}"),
        None => "'self'".into(),
    };
    let script = nonce.as_ref().map(|nonce| format!("script-src 'nonce-{nonce}'; ")).unwrap_or_default();
    let mut response = Response::text(200, frame(content, DEVICE_CSS, nonce.as_deref()));
    response.headers.set("content-type", "text/html; charset=utf-8");
    response.headers.set("content-security-policy", format!("default-src 'none'; style-src 'unsafe-inline'; font-src data:; {script}frame-ancestors 'none'; form-action {action}; base-uri 'none'"));
    response.headers.set("cache-control", "no-store");
    response.headers.set("pragma", "no-cache");
    response
}

const MARK: &str = "\u{2597}\u{2588}\u{2588}\u{259f}\u{2588}\u{2599}\u{2588}\u{2588}\u{2596}\n\u{259d}\u{2588}\u{2599}\u{2588}\u{2588}\u{2588}\u{2598}\u{2588}\u{2598}\n \u{2584}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2584} ";

pub fn landing(origin: &str, issuer: Option<&str>, version: &str) -> Response {
    let provider = match issuer {
        None => "(none \u{2014} customer-routed inference only)".to_string(),
        Some(issuer) => escape(reqwest::Url::parse(issuer).ok().and_then(|url| url.host_str().map(str::to_string)).as_deref().unwrap_or("")),
    };
    let body = format!(
        "<!doctype html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>Claude gateway for Amazon Bedrock, Google Cloud, and Microsoft Foundry</title>\n</head>\n<body style=\"font-family: 'Geist Mono', ui-monospace, monospace; margin: 1em;\">\n<pre style=\"line-height: 1; margin: 0 0 1em 0;\">{MARK}</pre>\n<pre style=\"margin: 0;\">\n<b>Claude gateway for Amazon Bedrock, Google Cloud, and Microsoft Foundry</b>\n\nRunning at {}\n\nTo connect from Dario Code:\n  Your admin provisions this gateway URL via managed settings\n  (forceLoginGatewayUrl) \u{2014} then /login connects here directly.\n\nIdentity provider   {provider}\nDiscovery           <a href=\"/.well-known/oauth-authorization-server\">/.well-known/oauth-authorization-server</a>\nVersion             {}\n</pre>\n</body>\n</html>",
        escape(origin),
        escape(version)
    );
    let mut response = Response::text(200, body);
    response.headers.set("content-type", "text/html; charset=utf-8");
    response.headers.set("content-security-policy", "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; form-action 'none'; base-uri 'none'");
    response.headers.set("cache-control", "no-store");
    response
}

pub struct Notice<'a> {
    pub text: &'a str,
    pub host: &'a str,
}

pub fn device(prefill: Option<&str>, error: Option<&str>, notice: Option<&Notice<'_>>, idp_origin: &str) -> Response {
    let refused = error.map(|error| format!("<p class=\"refused\" id=\"e\" role=\"alert\">{}</p>", escape(error))).unwrap_or_default();
    let under = match notice {
        Some(notice) => format!("<div class=\"under\">{refused}<aside class=\"notice\"><p>Notice from {}</p><p dir=\"auto\">{}</p></aside></div>", escape(notice.host), escape(notice.text)),
        None => refused,
    };
    let action = (!idp_origin.is_empty()).then_some(idp_origin);
    match prefill.filter(|code| !code.is_empty()) {
        Some(code) => page(
            &format!(
                "<h1>Approve sign-in?</h1>\n<p class=\"sub\">A device is requesting access to Claude Code. <strong>Only continue if this code matches the one shown on your device.</strong> If you didn't start this, select Deny.</p>\n<form method=\"post\" action=\"/device\">\n  <div class=\"code-display\">{0}</div>\n  <input type=\"hidden\" name=\"user_code\" value=\"{0}\">\n  <button class=\"go\" type=\"submit\">This matches my device \u{2014} continue</button>\n  <button class=\"deny\" type=\"submit\" formaction=\"/device/deny\">Deny</button>\n{under}</form>",
                escape(code)
            ),
            false,
            action,
        ),
        None => page(
            &format!(
                "<h1 id=\"h\">Enter the code from your device.</h1>\n<p class=\"sub\">Claude Code shows a short code when you sign in. Enter it here to connect \u{2014} then you'll sign in with your company identity provider.</p>\n<form method=\"post\" action=\"/device\">\n  <input class=\"code-input\" name=\"user_code\" aria-labelledby=\"h\"{} inputmode=\"latin\" autocomplete=\"off\" autocapitalize=\"characters\" autocorrect=\"off\" spellcheck=\"false\" placeholder=\"XXXX-XXXX\" maxlength=\"9\" autofocus required>\n  <button class=\"go\" type=\"submit\">Continue</button>\n{under}</form>",
                if error.is_some() { " aria-describedby=\"e\"" } else { "" }
            ),
            false,
            action,
        ),
    }
}

pub fn denied(stopped: bool) -> Response {
    if !stopped {
        return page("<h1>This sign-in isn&rsquo;t waiting for approval.</h1>\n<p class=\"sub\">It may have expired, or already been approved or stopped. If you approved a sign-in you didn&rsquo;t start, tell your IT administrator now.</p>", false, None);
    }
    page(&format!("{BROKEN_LINK}\n<h1>You stopped this sign-in.</h1>\n<p class=\"sub\">No access was granted, and the code is no longer valid. If you didn&rsquo;t start this sign-in, tell your IT administrator. If you stopped your own sign-in by mistake, start it again from your device.</p>"), false, None)
}

pub fn result(error: Option<&str>) -> Response {
    match error {
        Some(error) => page(
            &format!("{BROKEN_LINK}\n<h1>We couldn&rsquo;t finish signing you in.</h1>\n<p class=\"sub\">Close this tab and try signing in again. If the error persists, share the message below with your IT administrator.</p>\n<div class=\"detail\">{}</div>", escape(error)),
            false,
            None,
        ),
        None => page(&format!("{CHECKMARK}\n<h1>You&rsquo;re signed in.</h1>\n<p class=\"sub\">Return to your device \u{2014} it should connect within a few seconds. You can close this tab.</p>"), true, None),
    }
}
