use super::{platform, run};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Browser {
    pub name: String,
    pub id: String,
}

fn windows_prog_id(id: &str) -> Option<(&'static str, &'static str)> {
    Some(match id {
        "AppXq0fevzme2pys62n3e0fbqa7peapykr8v" => ("Edge", "com.microsoft.edge.old"),
        "MSEdgeDHTML" | "MSEdgeHTM" => ("Edge", "com.microsoft.edge"),
        "IE.HTTP" => ("Internet Explorer", "com.microsoft.ie"),
        "FirefoxURL" => ("Firefox", "org.mozilla.firefox"),
        "ChromeHTML" => ("Chrome", "com.google.chrome"),
        "BraveHTML" => ("Brave", "com.brave.Browser"),
        "BraveBHTML" => ("Brave Beta", "com.brave.Browser.beta"),
        "BraveSSHTM" => ("Brave Nightly", "com.brave.Browser.nightly"),
        _ => return None,
    })
}

static MAC_HANDLER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"LSHandlerRoleAll = "([^"-][^"]*?)";\s+?LSHandlerURLScheme = (?:http|https);"#).expect("valid pattern")
});
static PROG_ID: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"ProgId\s*REG_SZ\s*(\S+)").expect("valid pattern"));

pub fn mac_bundle_id(handlers: &str) -> String {
    MAC_HANDLER.captures(handlers).map_or_else(|| "com.apple.Safari".to_string(), |caps| caps[1].to_string())
}

pub fn linux_display_name(desktop: &str) -> String {
    let base = desktop.strip_suffix(".desktop").unwrap_or(desktop).replacen('-', " ", 1).to_lowercase();
    let mut out = String::with_capacity(base.len());
    let mut boundary = true;
    for ch in base.chars() {
        if boundary && !ch.is_whitespace() {
            out.extend(ch.to_uppercase());
        } else {
            out.push(ch);
        }
        boundary = ch.is_whitespace() || ch == '-';
    }
    out
}

pub fn default_browser() -> Result<Browser, String> {
    let timeout = std::time::Duration::from_secs(10);
    match platform() {
        "macos" => {
            let handlers = run("defaults", &["read", "com.apple.LaunchServices/com.apple.launchservices.secure", "LSHandlers"], None, timeout);
            if handlers.code != 0 {
                return Err("defaults read failed".to_string());
            }
            let id = mac_bundle_id(&handlers.stdout);
            let script = format!(
                "tell application \"Finder\" to set app_path to application file id \"{id}\" as string\ntell application \"System Events\" to get value of property list item \"CFBundleName\" of property list file (app_path & \":Contents:Info.plist\")"
            );
            let name = run("osascript", &["-e", &script], None, timeout);
            if name.code != 0 {
                return Err("osascript failed".to_string());
            }
            Ok(Browser { name: name.stdout.trim().to_string(), id })
        }
        "linux" => {
            let ran = run("xdg-mime", &["query", "default", "x-scheme-handler/http"], None, timeout);
            if ran.code != 0 {
                return Err("xdg-mime failed".to_string());
            }
            let id = ran.stdout.trim().to_string();
            Ok(Browser { name: linux_display_name(&id), id })
        }
        "wsl" => {
            let script = r#"(Get-ItemProperty -Path "HKCU:\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\http\UserChoice").ProgId"#;
            let encoded: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, encoded);
            let ran = run(
                "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
                &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded],
                None,
                timeout,
            );
            let id = match ran.stdout.trim() {
                "ChromeHTML" => "com.google.chrome",
                "BraveHTML" => "com.brave.Browser",
                "MSEdgeHTM" => "com.microsoft.edge",
                "FirefoxURL" => "org.mozilla.firefox",
                _ => return Err(format!("Unknown browser ID: {}", ran.stdout.trim())),
            };
            Ok(Browser { name: String::new(), id: id.to_string() })
        }
        "windows" => {
            let ran = run(
                "reg",
                &["QUERY", " HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\http\\UserChoice", "/v", "ProgId"],
                None,
                timeout,
            );
            let Some(caps) = PROG_ID.captures(&ran.stdout) else {
                return Err(format!("Cannot find Windows browser in stdout: {}", serde_json::Value::String(ran.stdout.clone())));
            };
            let id = caps[1].to_string();
            let Some((name, bundle)) = windows_prog_id(&id) else { return Err(format!("Unknown browser ID: {id}")) };
            Ok(Browser { name: name.to_string(), id: bundle.to_string() })
        }
        _ => Err("Only macOS, Linux, and Windows are supported".to_string()),
    }
}

pub fn family(id: &str) -> Option<&'static str> {
    Some(match id {
        "com.google.chrome" | "google-chrome.desktop" => "chrome",
        "com.brave.Browser" => "brave",
        "org.mozilla.firefox" | "firefox.desktop" => "firefox",
        "com.microsoft.msedge" | "com.microsoft.edge" | "com.microsoft.edgemac" | "microsoft-edge.desktop" => "edge",
        _ => return None,
    })
}

pub fn private_flag(family: &str) -> Option<&'static str> {
    Some(match family {
        "chrome" | "brave" => "--incognito",
        "firefox" => "--private-window",
        "edge" => "--inPrivate",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_names_parse_like_the_package() {
        let handlers = "{\n LSHandlerRoleAll = \"com.google.chrome\";\n LSHandlerURLScheme = https;\n}";
        assert_eq!(mac_bundle_id(handlers), "com.google.chrome");
        assert_eq!(mac_bundle_id("nothing"), "com.apple.Safari");
        assert_eq!(linux_display_name("google-chrome.desktop"), "Google Chrome");
        assert_eq!(linux_display_name("firefox.desktop"), "Firefox");
    }
}
