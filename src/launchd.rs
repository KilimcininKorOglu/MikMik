#![allow(dead_code)]

use std::path::{Path, PathBuf};

pub const LABEL: &str = "com.anthropic.claude-daemon";

pub fn plist_path(home: &Path) -> PathBuf {
    home.join("Library").join("LaunchAgents").join(format!("{LABEL}.plist"))
}

pub fn domain(uid: u32) -> String {
    format!("gui/{uid}")
}

pub fn service_target(uid: u32) -> String {
    format!("{}/{LABEL}", domain(uid))
}

fn xml(text: &str) -> String {
    text.replace(['\r', '\n'], " ").replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn render_plist(launcher: &[String], json_path: &str, log_path: &str, environment: &[(String, String)]) -> String {
    let launcher_rows: Vec<String> = launcher.iter().map(|argument| format!("    <string>{}</string>", xml(argument))).collect();
    let environment_rows: Vec<String> = environment.iter().map(|(key, value)| format!("    <key>{key}</key><string>{}</string>", xml(value))).collect();
    let mut lines: Vec<String> = vec![
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>".into(),
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">".into(),
        "<plist version=\"1.0\"><dict>".into(),
        format!("  <key>Label</key><string>{LABEL}</string>"),
        "  <key>ProgramArguments</key><array>".into(),
    ];
    lines.extend(launcher_rows);
    let (json, log) = (xml(json_path), xml(log_path));
    for row in ["daemon", "--json-path", json.as_str(), "--log-file", log.as_str(), "--origin", "service"] {
        lines.push(format!("    <string>{row}</string>"));
    }
    lines.push("  </array>".into());
    lines.push("  <key>EnvironmentVariables</key><dict>".into());
    lines.extend(environment_rows);
    lines.push("  </dict>".into());
    lines.push("  <key>RunAtLoad</key><true/>".into());
    lines.push("  <key>ProcessType</key><string>Interactive</string>".into());
    lines.push("  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>".into());
    lines.push("  <key>ThrottleInterval</key><integer>10</integer>".into());
    lines.push(format!("  <key>StandardOutPath</key><string>{log}</string>"));
    lines.push(format!("  <key>StandardErrorPath</key><string>{log}</string>"));
    lines.push("</dict></plist>".into());
    lines.join("\n") + "\n"
}

pub fn bootout(uid: u32) -> Vec<String> {
    vec!["bootout".into(), service_target(uid)]
}

pub fn bootstrap(uid: u32, plist: &Path) -> Vec<String> {
    vec!["bootstrap".into(), domain(uid), plist.display().to_string()]
}

pub fn kickstart(uid: u32) -> Vec<String> {
    vec!["kickstart".into(), service_target(uid)]
}

pub fn stop(uid: u32) -> Vec<String> {
    vec!["kill".into(), "SIGTERM".into(), service_target(uid)]
}

pub fn program_arguments(plist: &str) -> Option<Vec<String>> {
    let start = plist.find("<key>ProgramArguments</key><array>")? + "<key>ProgramArguments</key><array>".len();
    let block = &plist[start..start + plist[start..].find("</array>")?];
    let mut out = Vec::new();
    let mut rest = block;
    while let Some(open) = rest.find("<string>") {
        let after = &rest[open + "<string>".len()..];
        let close = after.find("</string>")?;
        out.push(after[..close].replace("&gt;", ">").replace("&lt;", "<").replace("&amp;", "&"));
        rest = &after[close + "</string>".len()..];
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> String {
        render_plist(
            &["/Users/a/.local/bin/claude".to_string()],
            "/tmp/daemon.json",
            "/tmp/a&b.log",
            &[("PATH".to_string(), "/usr/bin:/bin".to_string()), ("LANG".to_string(), "en_US<utf8>".to_string())],
        )
    }

    #[test]
    fn the_plist_keeps_the_service_alive_and_runs_at_load() {
        let text = sample();
        assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist"));
        assert!(text.contains("<key>Label</key><string>com.anthropic.claude-daemon</string>"));
        assert!(text.contains("<key>RunAtLoad</key><true/>"));
        assert!(text.contains("<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>"));
        assert!(text.contains("<key>ThrottleInterval</key><integer>10</integer>"));
        assert!(text.contains("    <string>--origin</string>\n    <string>service</string>\n  </array>"));
        assert!(text.ends_with("</dict></plist>\n"));
    }

    #[test]
    fn values_are_escaped_and_read_back() {
        let text = sample();
        assert!(text.contains("<string>/tmp/a&amp;b.log</string>"));
        assert!(text.contains("<key>LANG</key><string>en_US&lt;utf8&gt;</string>"));
        let arguments = program_arguments(&text).unwrap();
        assert_eq!(arguments, ["/Users/a/.local/bin/claude", "daemon", "--json-path", "/tmp/daemon.json", "--log-file", "/tmp/a&b.log", "--origin", "service"]);
    }

    #[test]
    fn launchctl_targets_the_gui_domain_of_the_user() {
        assert_eq!(bootout(501), ["bootout", "gui/501/com.anthropic.claude-daemon"]);
        assert_eq!(bootstrap(501, Path::new("/p.plist")), ["bootstrap", "gui/501", "/p.plist"]);
        assert_eq!(kickstart(501), ["kickstart", "gui/501/com.anthropic.claude-daemon"]);
        assert_eq!(stop(501), ["kill", "SIGTERM", "gui/501/com.anthropic.claude-daemon"]);
        assert_eq!(plist_path(Path::new("/Users/a")), Path::new("/Users/a/Library/LaunchAgents/com.anthropic.claude-daemon.plist"));
    }
}
