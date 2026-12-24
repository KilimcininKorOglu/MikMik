use std::process::Stdio;
use std::sync::{LazyLock, Mutex};

fn fixed_paths() -> bool {
    // A gate that no payload sets is on.
    !matches!(super::host::feature("bot_protected_tengu_velvety_gadget"), Some(serde_json::Value::Bool(false)))
}

const POWERSHELL: &str = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";

pub fn is_windows_path(text: &str) -> bool {
    static WINDOWS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^(?:[A-Za-z]:\\|\\\\)").expect("static regex"));
    WINDOWS.is_match(text)
}

fn wsl_share_distro(path: &str) -> Option<&str> {
    static SHARE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\\\\wsl(?:\.localhost|\$)\\([^\\]+)").expect("static regex"));
    SHARE.captures(path).and_then(|captures| captures.get(1)).map(|name| name.as_str())
}

pub fn same_distro(path: &str, distro: &str) -> bool {
    wsl_share_distro(path).is_none_or(|name| name == distro)
}

pub fn mounted_drive_path(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        .then(|| format!("/mnt/{}{}", (bytes[0] as char).to_ascii_lowercase(), path[2..].replace('\\', "/")))
}

fn wslpath(args: &[&str]) -> Option<String> {
    let run = |program: &str| {
        crate::platform::command(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok().filter(|output| output.status.success())
    };
    let output = if fixed_paths() { run("/usr/bin/wslpath").or_else(|| run("/bin/wslpath")) } else { run("wslpath") }?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string()).filter(|path| !path.is_empty())
}

pub fn to_local_path(path: &str, distro: Option<&str>) -> String {
    if path.is_empty() {
        return String::new();
    }
    if let (Some(distro), Some(name)) = (distro, wsl_share_distro(path)) {
        if name != distro {
            return path.to_string();
        }
    }
    wslpath(&["-u", path]).or_else(|| mounted_drive_path(path)).unwrap_or_else(|| path.replace('\\', "/"))
}

pub fn windows_user_profile() -> Option<String> {
    static PROFILE: Mutex<Option<Option<String>>> = Mutex::new(None);
    let mut slot = PROFILE.lock().unwrap_or_else(|poison| poison.into_inner());
    slot.get_or_insert_with(|| {
        let program = if fixed_paths() { POWERSHELL } else { "powershell.exe" };
        let output = crate::platform::command(program)
            .args(["-NoProfile", "-NonInteractive", "-Command", "$env:USERPROFILE"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .filter(|profile| !profile.is_empty());
        if output.is_none() {
            super::host::debug_log("Unable to get Windows USERPROFILE via PowerShell");
        }
        output
    })
    .clone()
}

fn route_gateway(table: &str) -> Option<String> {
    let hex = table.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let gateway = *fields.get(2)?;
        (fields.len() >= 9
            && fields[1] == "00000000"
            && fields[7] == "00000000"
            && gateway.len() == 8
            && gateway != "00000000"
            && gateway.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(gateway)
    })?;
    let [a, b, c, d] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    Some(format!("{d}.{c}.{b}.{a}"))
}

pub fn windows_host_address(port: u16, reachable: impl Fn(&str, u16) -> bool) -> String {
    let gateway = if fixed_paths() {
        std::fs::read_to_string("/proc/net/route").ok().and_then(|table| route_gateway(&table))
    } else {
        crate::platform::command("sh")
            .args(["-c", "ip route show | grep -i default"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| {
                static VIA: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"default via (\d+\.\d+\.\d+\.\d+)").expect("static regex"));
                VIA.captures(&String::from_utf8_lossy(&output.stdout)).and_then(|captures| captures.get(1)).map(|ip| ip.as_str().to_string())
            })
    };
    gateway.filter(|ip| reachable(ip, port)).unwrap_or_else(|| "127.0.0.1".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_paths_map_under_mnt_and_other_distros_stay() {
        assert!(is_windows_path("C:\\Users\\me\\a.png"));
        assert!(is_windows_path("\\\\wsl.localhost\\Ubuntu\\home"));
        assert!(!is_windows_path("/home/me/a.png"));
        assert_eq!(mounted_drive_path("C:\\Users\\me"), Some("/mnt/c/Users/me".into()));
        assert_eq!(mounted_drive_path("/home"), None);
        assert!(same_distro("\\\\wsl.localhost\\Ubuntu\\home\\me", "Ubuntu"));
        assert!(!same_distro("\\\\wsl$\\Debian\\home", "Ubuntu"));
        assert!(same_distro("C:\\work", "Ubuntu"));
        assert_eq!(to_local_path("\\\\wsl$\\Debian\\home", Some("Ubuntu")), "\\\\wsl$\\Debian\\home");
    }

    #[test]
    fn the_default_route_names_the_windows_host() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
eth0\t00000000\t0100A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0\n\
eth0\t0000A8C0\t00000000\t0001\t0\t0\t0\t00F0FFFF\t0\t0\t0\n";
        assert_eq!(route_gateway(table).as_deref(), Some("192.168.0.1"));
        assert_eq!(route_gateway("Iface\tDestination\n"), None);
    }
}
