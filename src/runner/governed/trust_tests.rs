use super::*;

fn scratch(name: &str) -> PathBuf {
    crate::util::test_kit::scratch(&format!("claude-runner-trust-{name}"))
}

fn block(tag: &str) -> String {
    use base64::Engine;
    let body = base64::engine::general_purpose::STANDARD.encode(format!("not a certificate {tag}"));
    format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----")
}

fn var(name: &str, value: &str) -> Var {
    Var { name: name.into(), value: value.into() }
}

fn routing() -> Routing {
    Routing { governed_hosts: vec!["github.com".into(), "ghe.acme.com".into()], mount_base_url: "https://mount.example/git".into(), push_base_url: Some("https://mount.example/push".into()) }
}

#[test]
fn the_trust_bundle_is_the_public_roots_plus_the_operators_own() {
    let dir = scratch("bundle");
    let roots = dir.join("roots.pem");
    std::fs::write(&roots, format!("{}\n{}", block("a"), block("b"))).unwrap();
    let operator = dir.join("company.pem");
    std::fs::write(&operator, format!("{}\n{}\n", block("b"), block("c"))).unwrap();
    let out = dir.join("bundle.pem");
    let missing = dir.join("missing.pem");
    let mut debug = Vec::new();
    let got = build(operator.to_str().unwrap(), &out, &[missing.to_str().unwrap(), roots.to_str().unwrap()], &mut |l| debug.push(l));
    assert_eq!(got, Bundle::Built { path: out.clone(), left_out: 0, unjudged: 3 });
    assert_eq!(std::fs::read_to_string(&out).unwrap(), format!("{}\n{}\n{}\n", block("a"), block("b"), block("c")));
    assert_eq!(std::fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(debug.iter().any(|l| l == "[runner:session] governed git: kept 3 certificate block(s) in the trust bundle without checking their keys against the deny list, because this runtime could not parse them or read their keys"));

    let roots_only = [roots.to_str().unwrap()];
    let mut quiet = |_: String| {};
    assert_eq!(build(missing.to_str().unwrap(), &out, &roots_only, &mut quiet), Bundle::Unavailable("file_unreadable"));
    std::fs::write(&operator, "-----BEGIN TRUSTED CERTIFICATE-----\nAAAA\n-----END TRUSTED CERTIFICATE-----\n").unwrap();
    assert_eq!(build(operator.to_str().unwrap(), &out, &roots_only, &mut quiet), Bundle::Unavailable("file_other_certificate_kinds"));
    std::fs::write(&operator, "no pem here").unwrap();
    assert_eq!(build(operator.to_str().unwrap(), &out, &roots_only, &mut quiet), Bundle::Unavailable("file_not_pem"));
    std::fs::write(&operator, block("c")).unwrap();
    assert_eq!(build(operator.to_str().unwrap(), &out, &[missing.to_str().unwrap()], &mut quiet), Bundle::Unavailable("no_system_roots"));
    std::fs::write(&operator, vec![b'x'; OPERATOR_FILE_MAX as usize + 1]).unwrap();
    assert_eq!(build(operator.to_str().unwrap(), &out, &roots_only, &mut quiet), Bundle::Unavailable("file_too_large"));
}

#[test]
fn the_runners_bundle_needs_routing_and_a_session_of_its_own() {
    let operator = Operator { certificate_file: vec![var("GIT_SSL_CAINFO", "/nowhere/company.pem")], skip_verification: Vec::new() };
    let mut shared = Trust::new(operator.clone(), Some(routing()), PathBuf::from("/nowhere/b.pem"), true);
    shared.build(&[], &mut |_| {});
    assert_eq!(shared.bundle, Bundle::Unavailable("shared_with_other_sessions"));
    let warning = bundle_warning(&shared).unwrap();
    assert!(warning.starts_with("[runner:warn] governed git: GIT_SSL_CAINFO is set on this runner and this runner runs more than one session at a time (--capacity above 1)"));
    assert!(warning.ends_with("Run with --capacity 1, or put the public certificate authorities into your company's file yourself. Otherwise unset the variable for the runner and name your company's file for your own server in the machine's system git config (an http.<your server's URL>.sslCAInfo entry)."));
    let mut unrouted = Trust::new(operator, None, PathBuf::from("/nowhere/b.pem"), false);
    unrouted.build(&[], &mut |_| {});
    assert_eq!(unrouted.bundle, Bundle::Unavailable("variable_unset"));
    assert_eq!(bundle_warning(&unrouted), None);
    assert_eq!(
        left_out_warning(&[&Bundle::Built { path: "/b".into(), left_out: 2, unjudged: 0 }, &Bundle::Unavailable("x")]).unwrap(),
        "[runner:warn] governed git: the certificate file the runner builds for Anthropic-managed git (the git mount) leaves out 2 certificates because of Claude Code's deny list, from this machine's public certificate authorities or the file GIT_SSL_CAINFO names. A git given this file does not trust them for the mount."
    );
}

#[test]
fn the_runners_own_fetch_from_the_mount_checks_it_against_the_bundle() {
    let operator = Operator { certificate_file: vec![var("GIT_SSL_CAINFO", "/c.pem")], skip_verification: vec![var("GIT_SSL_NO_VERIFY", "1")] };
    let mut trust = Trust::new(operator, Some(routing()), PathBuf::from("/b.pem"), false);
    trust.bundle = Bundle::Built { path: "/b.pem".into(), left_out: 0, unjudged: 0 };
    let url = "https://mount.example/git/github.com/acme/web";
    let got = prep(&trust, url, true);
    assert_eq!(got.unset, vec!["GIT_SSL_CAINFO".to_string(), "GIT_SSL_NO_VERIFY".to_string()]);
    assert_eq!(
        got.entries,
        vec![
            ("http.sslCAInfo".to_string(), "/b.pem".to_string()),
            ("http.https://mount.example.sslCAInfo".to_string(), "/b.pem".to_string()),
            (format!("http.{url}.sslCAInfo"), "/b.pem".to_string()),
        ]
    );
    assert_eq!((got.decision.certificate_file, got.decision.skip_verification, got.decision.mount_entries), ("moved", "pinned_off", true));
    assert_eq!(prep(&trust, url, false).decision.certificate_file, "left_direct_target");
    trust.bundle = Bundle::Unavailable("no_system_roots");
    let fallback = prep(&trust, url, true);
    assert_eq!((fallback.decision.certificate_file, fallback.unset.clone()), ("left_no_trust_bundle", vec!["GIT_SSL_NO_VERIFY".to_string()]));
    let hooked = hook(&trust, true);
    assert_eq!(hooked.decision.skip_verification, "moved");
    assert_eq!(hooked.entries[0], ("http.sslVerify".to_string(), "false".to_string()));
    assert!(hooked.entries.contains(&("http.https://mount.example/git.sslVerify".to_string(), "true".to_string())));
    assert!(hook(&trust, false).is_empty());
}

#[test]
fn the_childs_certificate_settings_move_into_git_config() {
    let operator = Operator { certificate_file: vec![var("GIT_SSL_CAINFO", "/c.pem")], skip_verification: Vec::new() };
    let mut trust = Trust::new(operator, Some(routing()), PathBuf::from("/b.pem"), false);
    trust.bundle = Bundle::Built { path: "/b.pem".into(), left_out: 0, unjudged: 0 };
    let served = Served::default();
    let (env, bundle) = child(&trust, &served, true, &mut || true, &mut |_| unreachable!());
    assert_eq!(bundle, trust.bundle);
    assert_eq!(env.decision.certificate_file, "moved");
    assert!(env.decision.mount_entries);
    assert_eq!(env.unset, vec!["GIT_SSL_CAINFO".to_string()]);
    assert_eq!(
        env.file_seed_lines,
        "\n[http]\n\tsslCAInfo = \"/c.pem\"\n[http \"https://mount.example\"]\n\tsslCAInfo = \"/b.pem\"\n[http \"https://mount.example/git\"]\n\tsslCAInfo = \"/b.pem\"\n[http \"https://mount.example/push\"]\n\tsslCAInfo = \"/b.pem\"\n[http \"https://mount.example\"]\n\tsslVerify = true\n[http \"https://mount.example/git\"]\n\tsslVerify = true\n[http \"https://mount.example/push\"]\n\tsslVerify = true\n[http \"https://github.com/\"]\n\tsslVerify = true\n[http \"https://ghe.acme.com/\"]\n\tsslVerify = true\n"
    );
    let vars = child_env(Some(&env), Some("2"), None, Some("'core.x=1'"));
    assert_eq!(vars[0], ("GIT_SSL_CAINFO".to_string(), None));
    assert_eq!(vars[1], ("GIT_CONFIG_COUNT".to_string(), Some((2 + env.entries.len()).to_string())));
    assert_eq!(vars[2], ("GIT_CONFIG_KEY_2".to_string(), Some("http.sslCAInfo".to_string())));
    let parameters = vars.iter().find(|(k, _)| k == "GIT_CONFIG_PARAMETERS").unwrap().1.clone().unwrap();
    assert!(parameters.starts_with("'core.x=1' 'http.https://mount.example.sslCAInfo=/b.pem'"));
    assert!(!parameters.contains("sslVerify=false"));

    let served = Served { certificate_file: Some(" /served.pem ".into()), sets_skip_verification: false };
    let mut asked = Vec::new();
    let (env, bundle) = child(&trust, &served, true, &mut || true, &mut |file| {
        asked.push(file.to_string());
        Bundle::Unavailable("file_unreadable")
    });
    assert_eq!((asked, bundle.clone()), (vec!["/served.pem".to_string()], Bundle::Unavailable("file_unreadable")));
    assert!(!env.decision.mount_entries);

    let (old, _) = child(&trust, &Served::default(), true, &mut || false, &mut |_| unreachable!());
    assert_eq!(old.decision.certificate_file, "left_old_git");
    assert!(old.unset.is_empty());
    let runner_mount = prep(&trust, "https://mount.example/git", true).decision;
    let advice = advice(&Advice {
        governed_hosts: &routing().governed_hosts,
        git_config_arm: true,
        child: &old.decision,
        child_bundle: &trust.bundle,
        server_sets_certificate_file: false,
        runner_mount_git: &runner_mount,
        raw_git_version: "git version 2.30.1",
        hosts_covered_by_no_proxy: &["ghe.acme.com".to_string()],
        client_certificate_variables_set: &["GIT_SSL_CERT"],
    });
    assert_eq!(advice.len(), 3);
    assert_eq!(
        advice[0],
        "[runner:warn] governed git: GIT_SSL_CAINFO is set on this runner and the server governs hosts github.com, ghe.acme.com. git lets that variable override the CA file named in git config, for every host, so inside a session git rejects the session relay's certificate for those hosts. This machine's git (git version 2.30.1) could not be confirmed as 2.31 or newer, so the runner leaves the variable as it is. The runner's own fetches from Anthropic-managed git (the git mount), before and after the session, do not use the variable: they check the mount against a certificate file the runner builds for the session, the public certificate authorities plus yours. The runner leaves your lifecycle hooks (checkout, post-session) alone: they inherit this variable from the runner's environment as it is. Upgrade git, or add your CA to the machine's system certificate bundle and unset the variable for the runner."
    );
    assert!(advice[1].starts_with("[runner:warn] governed git: this machine's NO_PROXY appears to cover governed host ghe.acme.com."));
    assert!(advice[2].starts_with("[runner:warn] governed git: GIT_SSL_CERT is set on this runner, a TLS client certificate that git offers to every server, and the server governs host ghe.acme.com."));
}

#[test]
fn no_proxy_entries_and_config_counts_read_as_the_reference_reads_them() {
    let governed = vec!["github.com".to_string(), "ghe.acme.com".to_string()];
    assert_eq!(hosts_covered_by_no_proxy(&governed, Some("localhost, .acme.com:443")), vec!["ghe.acme.com".to_string()]);
    assert_eq!(hosts_covered_by_no_proxy(&governed, Some("*")), governed);
    assert!(hosts_covered_by_no_proxy(&governed, None).is_empty());
    let entries = vec![("a.b".to_string(), "1".to_string())];
    assert_eq!(config_count(Some("x"), &entries)[0], ("GIT_CONFIG_COUNT".to_string(), Some("1".to_string())));
    assert_eq!(config_count(Some(" 3 "), &entries)[1], ("GIT_CONFIG_KEY_3".to_string(), Some("a.b".to_string())));
    assert_eq!(git_version("git version 2.39.5 (Apple Git-154)"), Some((2, 39)));
    assert!(at_least(Some((2, 31)), GIT_READS_ENV_CONFIG) && !at_least(None, GIT_READS_ENV_CONFIG));
}
