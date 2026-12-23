mod admin;
pub(crate) mod aws;
mod azure;
mod capability;
mod check;
mod desktop;
mod google;
pub(crate) mod http;
mod js;
mod load_test;
mod meter;
mod net;
mod oidc;
mod pages;
pub(crate) mod pem;
mod pg;
pub(crate) mod schema;
mod serve;
pub(crate) mod session;
mod store;
mod upstream;
mod wif;
mod yaml;
mod zod;

use js::Js;

fn protocol(oidc: bool, cri: bool) -> String {
    const DOCUMENT: &str = include_str!("protocol/protocol.md");
    const NO_IDP: &str = include_str!("protocol/no_idp.md");
    const CRI: &str = include_str!("protocol/cri.md");
    let mut text = if oidc { DOCUMENT.to_string() } else { DOCUMENT.replacen("## Flow", &format!("{NO_IDP}## Flow"), 1) };
    if cri {
        text.push_str(CRI);
    }
    text
}

#[derive(Debug, Default, PartialEq)]
struct Args {
    config: Option<String>,
    check: Option<Vec<String>>,
}

fn parse(rest: &[String]) -> Args {
    let mut args = Args::default();
    let mut index = 0;
    while index < rest.len() {
        let arg = rest[index].as_str();
        index += 1;
        if arg == "--" {
            break;
        }
        if let Some(value) = arg.strip_prefix("--config=") {
            args.config = Some(value.to_string());
        } else if arg == "--config" {
            if let Some(value) = rest.get(index) {
                args.config = Some(value.clone());
                index += 1;
            }
        } else if let Some(value) = arg.strip_prefix("--check=") {
            args.check.get_or_insert_with(Vec::new).push(value.to_string());
        } else if arg == "--check" {
            let values = args.check.get_or_insert_with(Vec::new);
            while let Some(value) = rest.get(index).filter(|value| !value.starts_with('-')) {
                values.push(value.clone());
                index += 1;
            }
        }
    }
    args
}

fn unknown_checks(checks: &[String]) -> Vec<&str> {
    checks.iter().flat_map(|check| check.split(',')).filter(|check| *check != "config").collect()
}

pub async fn run(rest: &[String]) -> i32 {
    let args = parse(rest);
    let Some(config) = args.config else {
        eprintln!("error: required option '--config <path>' not specified");
        return 1;
    };
    if let Some(checks) = &args.check {
        let unknown = unknown_checks(checks);
        if !unknown.is_empty() {
            crate::console::cli_error!("mikmik gateway: unknown --check {}. Available: config", unknown.join(", "));
            return 1;
        }
    }
    let checking = args.check.is_some();
    let loaded = match crate::managed_settings::gateway_refusal() {
        Some(refusal) => Err(refusal.to_string()),
        None => load(&config),
    };
    if !checking {
        let started = match loaded {
            Ok(_) if cfg!(windows) => Err("mikmik gateway is not supported on Windows. Deploy on Linux (recommended for production) or macOS.".to_string()),
            Ok(parsed) => serve::start(&config, parsed, serve::Options::default()).await,
            Err(message) => Err(message),
        };
        return match started {
            Ok(running) => serve::drain_on_signal(running).await,
            Err(message) => {
                failed(&message);
                1
            }
        };
    }
    let served = loaded.and_then(|parsed| check::policies(&parsed).map(|served| (parsed, served)));
    match served {
        Err(message) => eprintln!("mikmik gateway: {message}"),
        Ok((parsed, served)) => {
            for warning in check::warnings(&parsed, served.as_ref().map(|policies| policies.served.as_slice()), &crate::env_registry::process_env) {
                check::log("warn", &warning);
            }
            println!("{config}: no errors found. This does not check the database, identity provider, upstreams, credentials, certificates, or listen address.");
            return 0;
        }
    }
    1
}

fn failed(message: &str) {
    if check::json_logs() {
        check::log("error", &format!("mikmik gateway: {message}"));
    } else {
        eprintln!("mikmik gateway: {message}");
    }
}

fn load(path: &str) -> Result<Js, String> {
    let text = read_text(path)?;
    let parsed = yaml::parse(&text)?;
    let filled = fill(parsed)?;
    if let Js::Obj(map) = &filled {
        if map.contains_key("dev") {
            return Err("`dev:` was removed \u{2014} the gateway is Postgres-only. Set store.postgres_url (local: docker run --rm -p 5432:5432 -e POSTGRES_HOST_AUTH_METHOD=trust postgres)".into());
        }
    }
    schema::config().parse(&filled)
}

fn read_text(path: &str) -> Result<String, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) => Err(node_error(&error, "open", path)),
    }
}

fn node_error(error: &std::io::Error, syscall: &str, path: &str) -> String {
    match crate::platform::errno(&error) {
        Some(code) if code == libc::ENOENT => format!("ENOENT: no such file or directory, {syscall} '{path}'"),
        Some(code) if code == libc::EACCES => format!("EACCES: permission denied, {syscall} '{path}'"),
        Some(code) if code == libc::EISDIR => "EISDIR: illegal operation on a directory, read".to_string(),
        Some(code) if code == libc::ENOTDIR => format!("ENOTDIR: not a directory, {syscall} '{path}'"),
        _ => error.to_string(),
    }
}

fn fill(value: Js) -> Result<Js, String> {
    match value {
        Js::Str(text) => fill_text(&text).map(Js::Str),
        Js::Arr(items) => items.into_iter().map(fill).collect::<Result<Vec<_>, _>>().map(Js::Arr),
        Js::Obj(map) => map.into_iter().map(|(key, value)| fill(value).map(|value| (key, value))).collect::<Result<_, _>>().map(Js::Obj),
        other => Ok(other),
    }
}

fn fill_text(text: &str) -> Result<String, String> {
    let whole_file = text.strip_prefix("${file:").and_then(|rest| rest.strip_suffix('}'));
    if let Some(path) = whole_file.filter(|path| !path.is_empty() && !path.contains(['\n', '\r', '\u{2028}', '\u{2029}'])) {
        if !crate::platform::is_absolute(path) {
            return Err(format!("${{file:}} path must be absolute: {path}"));
        }
        return read_text(path).map(|contents| js_trim(&contents).to_string());
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let name_len = after.bytes().take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_').count();
        if name_len == 0 || after.as_bytes().get(name_len) != Some(&b'}') {
            out.push_str(&rest[..start + 2]);
            rest = after;
            continue;
        }
        let name = &after[..name_len];
        let value = crate::runtime_env::var(name).map_err(|_| format!("undefined env var in config: {name}"))?;
        out.push_str(&rest[..start]);
        out.push_str(&value);
        rest = &after[name_len + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn check_values_collect_across_repeats_and_split_on_commas() {
        let args = parse(&strings(&["--check", "config", "extra", "--config", "a.yaml", "--check=x,", "--config=b.yaml"]));
        assert_eq!(args.config.as_deref(), Some("b.yaml"));
        assert_eq!(args.check, Some(strings(&["config", "extra", "x,"])));
        assert_eq!(unknown_checks(args.check.as_deref().unwrap()), vec!["extra", "x", ""]);
    }

    #[test]
    fn config_values_fill_from_env_and_absolute_files() {
        let dir = std::env::temp_dir().join(format!("gateway-fill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("secret");
        std::fs::write(&secret, "  s3cret\n").unwrap();
        assert_eq!(fill_text(&format!("${{file:{}}}", secret.display())).unwrap(), "s3cret");
        assert_eq!(fill_text("${file:relative/path}").unwrap_err(), "${file:} path must be absolute: relative/path");
        assert_eq!(fill_text("left ${ GATEWAY_NOT_A_NAME} $HOME").unwrap(), "left ${ GATEWAY_NOT_A_NAME} $HOME");
        assert_eq!(
            fill_text("x-${CLAUDE_GATEWAY_FILL_TEST_UNSET_9F2}").unwrap_err(),
            "undefined env var in config: CLAUDE_GATEWAY_FILL_TEST_UNSET_9F2"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dev_section_and_a_missing_file_are_refused_with_the_references_words() {
        let dir = std::env::temp_dir().join(format!("gateway-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("gateway.yaml");
        std::fs::write(&config, "dev:\n  enabled: true\n").unwrap();
        assert!(load(config.to_str().unwrap()).unwrap_err().starts_with("`dev:` was removed \u{2014} the gateway is Postgres-only."));
        let missing = dir.join("missing.yaml");
        let missing = missing.to_str().unwrap();
        assert_eq!(load(missing).unwrap_err(), format!("ENOENT: no such file or directory, open '{missing}'"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
