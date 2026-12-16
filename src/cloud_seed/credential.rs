use std::sync::LazyLock;

use regex::Regex;

const BACKUP_MARKS: &str = r"\.sw[a-p]|\.un~|\.rej|\.save\.\d+|\.save|\.tmp|\.temp|\.bak|\.old|\.orig|\.backup|\.~\d+~|~";
const COPY_MARKS: &str = r"\.part(?:ial)?|\.(?:cr)?download| copy| - copy| \d+| ?\(\d+\)| \([^()/]*(?:conflict|copy)[^()/]*\)|\.sync-conflict-[\w-]+";
const READINGS_CAP: usize = 64;
const NAME_CAP: usize = 255;
const TRAILING: &[char] = &['\n', '\r', '\u{2028}', '\u{2029}', '.', ' '];

const CREDENTIAL_DIRECTORIES: [&str; 6] = [".ssh", ".aws", ".azure", ".gnupg", ".kube", ".docker"];
const CREDENTIAL_SEQUENCES: &[&[&str]] = &[
    &[".config", "git"], &[".config", "gh"], &[".config", "glab-cli"], &[".config", "gcloud"], &["appdata", "roaming", "gcloud"],
    &[".cargo", "credentials"], &[".cargo", "credentials.toml"], &[".gem", "credentials"], &[".m2", "settings.xml"],
    &[".gradle", "gradle.properties"], &["documents", "powershell", "profile.ps1"], &["documents", "windowspowershell", "profile.ps1"],
    &[".config", "powershell", "profile.ps1"], &[".claude", "settings.json"], &[".claude", "settings.local.json"],
    &[".claude", "state", "unattended-serving-consent.json"], &[".claude", "state", "device-mcp-consent.json"],
    &[".claude", "state", "device-mcp-snapshot.json"], &[".claude", "state", "served-calls"], &[".claude", "state", "settings-review.json"],
    &[".claude", "state"], &["appdata", "roaming", "github cli"], &["appdata", "roaming", "gh"], &["appdata", "roaming", "glab-cli"],
    &["appdata", "roaming", "gnupg"], &["appdata", "local", "microsoft", "credentials"], &["appdata", "roaming", "microsoft", "credentials"],
    &["appdata", "local", "microsoft", "vault"], &["appdata", "roaming", "microsoft", "vault"], &["appdata", "roaming", "microsoft", "protect"],
    &["library", "keychains"],
];
const CREDENTIAL_FILES: &[&str] = &[
    ".netrc", "_netrc", ".git-credentials", ".gitconfig", ".credentials.json", ".device-keys.json", ".claude.json", ".envrc", ".mcp.json",
    ".npmrc", ".yarnrc", ".yarnrc.yml", ".pypirc", ".pgpass", ".my.cnf", ".mylogin.cnf", ".terraformrc", "terraform.rc",
    "credentials.tfrc.json", ".boto", ".s3cfg", "kubeconfig", "kubeconfig.yaml", "kubeconfig.yml", "kubeconfig.json", ".bashrc",
    ".bash_profile", ".bash_login", ".bash_logout", ".bash_aliases", ".profile", ".zshrc", ".zshenv", ".zprofile", ".zlogin", ".zlogout",
    "config.fish", "microsoft.powershell_profile.ps1", "microsoft.vscode_profile.ps1", "microsoft.powershellise_profile.ps1", ".bash_history",
    ".zsh_history", "fish_history", "consolehost_history.txt", ".python_history", ".node_repl_history", ".psql_history", ".mysql_history",
];
const CLAUDE_STATE: [&str; 4] = ["remote-settings-consent.json", "remote-settings-helper-consent", "remote-settings.json", "policy-limits.json"];
const SAMPLE_SUFFIXES: [&str; 4] = ["example", "sample", "template", "dist"];
const MARK_STARTS: &str = ".~ (#\n\r\u{2028}\u{2029}. ";

static ANY_MARK_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("(?i)(?:{BACKUP_MARKS}|{COPY_MARKS})$")).expect("static regex"));
static BACKUP_MARK_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("(?i)(?:{BACKUP_MARKS})$")).expect("static regex"));
static WHOLE_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("(?i)^(?:{BACKUP_MARKS}|{COPY_MARKS})$")).expect("static regex"));
static LAST_EXTENSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.[^./]+$").expect("static regex"));
static NUMBERED_EXTENSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\.\d+$").expect("static regex"));
static EMACS_BACKUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~[^/~.][^/~]*$").expect("static regex"));
static MERGE_SIDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)^(.*)_(?:BACKUP|BASE|LOCAL|REMOTE)_(?:[LR]CONFL_)?\d{2,}(\.[^./]*)?$").expect("static regex"));
static KEY_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)(?:\.(?:pem|key|p12|pfx|keystore|jks)|_(?:rsa|dsa|ecdsa|ed25519)(?:_sk(?:_rk(?:_.*)?)?)?|secrets?\.(?:ya?ml|json|toml))$")
        .expect("static regex")
});
static TFVARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^(.*)\.tfvars(?:\.json)?$").expect("static regex"));
static INVISIBLE: LazyLock<Regex> = LazyLock::new(|| Regex::new("[\u{200c}-\u{200f}\u{202a}-\u{202e}\u{206a}-\u{206f}\u{feff}]").expect("static regex"));

fn uniq(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

fn dot_or_empty(name: &str) -> bool {
    matches!(name, "" | "." | "..")
}

fn fold(name: &str, strip_stream: bool) -> String {
    let lower = name.to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s");
    let visible = INVISIBLE.replace_all(&lower, "").into_owned();
    let cut = if strip_stream { visible.split(':').next().unwrap_or("").to_string() } else { visible };
    let trimmed = cut.trim_end_matches(['.', ' ']).to_string();
    if trimmed.is_empty() { lower } else { trimmed }
}

fn folds(name: &str) -> Vec<Box<dyn Fn(&str) -> String>> {
    let mut out: Vec<Box<dyn Fn(&str) -> String>> = vec![Box::new(|text: &str| fold(text, true))];
    if name.contains(':') {
        out.push(Box::new(|text: &str| fold(text, false)));
        out.push(Box::new(|text: &str| fold(&Regex::new(r":[^:]*$").expect("static regex").replace(text, ""), false)));
        out.push(Box::new(|text: &str| fold(&Regex::new(r":[^:]*:[^:]*$").expect("static regex").replace(text, ""), false)));
        out.push(Box::new(|text: &str| fold(&Regex::new(r"(?s):.*$").expect("static regex").replace(text, ""), false)));
    }
    out
}

fn trim_trailing(name: &str) -> String {
    name.trim_end_matches(TRAILING).to_string()
}

fn strip_suffix_match(name: &str, pattern: &Regex) -> String {
    match pattern.find(name) {
        Some(found) if found.start() > 0 => name[..found.start()].to_string(),
        _ => name.to_string(),
    }
}

fn without_mark(name: &str) -> String {
    strip_suffix_match(name, &ANY_MARK_END)
}

fn without_backup_mark(name: &str) -> String {
    strip_suffix_match(name, &BACKUP_MARK_END)
}

fn without_inner_mark(name: &str) -> String {
    let Some(extension) = LAST_EXTENSION.find(name) else { return name.to_string() };
    let ext = extension.as_str();
    if WHOLE_MARK.is_match(ext) || NUMBERED_EXTENSION.is_match(ext) {
        return name.to_string();
    }
    let stem = &name[..extension.start()];
    match ANY_MARK_END.find(stem) {
        Some(found) => format!("{}{ext}", &stem[..found.start()]),
        None => name.to_string(),
    }
}

fn without_emacs_backup(name: &str) -> String {
    strip_suffix_match(name, &EMACS_BACKUP)
}

fn without_merge_side(name: &str) -> String {
    match MERGE_SIDE.captures(name) {
        Some(caps) => {
            let kept = format!("{}{}", caps.get(1).map_or("", |m| m.as_str()), caps.get(2).map_or("", |m| m.as_str()));
            if kept.is_empty() { name.to_string() } else { kept }
        }
        None => name.to_string(),
    }
}

fn unhash(name: &str) -> String {
    if name.chars().count() > 2 && name.starts_with('#') && name.ends_with('#') {
        name[1..name.len() - 1].to_string()
    } else {
        name.to_string()
    }
}

fn unlock(name: &str) -> String {
    if name.chars().count() > 2 && name.starts_with(".#") { name[2..].to_string() } else { name.to_string() }
}

fn undot(name: &str) -> String {
    if name.len() > 1 && name.starts_with('.') { name[1..].to_string() } else { name.to_string() }
}

type Transform = fn(&str) -> String;
const COMMON: [Transform; 5] = [without_emacs_backup, without_merge_side, unhash, unlock, trim_trailing];

fn transforms(leading_dot: bool, copy_marks: bool) -> Vec<Transform> {
    let mut out: Vec<Transform> = if leading_dot || copy_marks {
        vec![without_mark as Transform, without_inner_mark as Transform]
    } else {
        vec![without_backup_mark as Transform]
    };
    out.extend(COMMON);
    if leading_dot {
        out.push(undot as Transform);
    }
    out
}

fn readings_with(name: &str, leading_dot: bool, copy_marks: bool) -> Vec<String> {
    let steps = transforms(leading_dot, copy_marks);
    if steps.iter().all(|step| step(name) == name) {
        return vec![name.to_string()];
    }
    let mut seen = vec![name.to_string()];
    let mut frontier = vec![name.to_string()];
    while !frontier.is_empty() && seen.len() <= READINGS_CAP {
        let next: Vec<String> = uniq(frontier.iter().flat_map(|word| steps.iter().map(move |step| step(word.as_str()))))
            .into_iter()
            .filter(|word| !seen.contains(word) && !dot_or_empty(word))
            .collect();
        seen.extend(next.iter().cloned());
        frontier = next;
    }
    seen
}

fn readings(name: &str, leading_dot: bool) -> Vec<String> {
    readings_with(name, leading_dot, true)
}

fn only_marks(name: &str) -> bool {
    if dot_or_empty(name) || name.chars().count() > NAME_CAP || !name.chars().next().is_some_and(|c| MARK_STARTS.contains(c)) {
        return false;
    }
    let mut current = name.to_string();
    loop {
        let trimmed = trim_trailing(&ANY_MARK_END.replace(&current, ""));
        let unwrapped = unhash(&trimmed);
        let next = if unwrapped == trimmed { unlock(&trimmed) } else { unwrapped };
        if next.is_empty() {
            return true;
        }
        if next == current {
            return false;
        }
        current = next;
    }
}

fn settle(name: &str, steps: &[Transform]) -> String {
    if name.chars().count() > NAME_CAP {
        return name.to_string();
    }
    let mut current = name.to_string();
    loop {
        let next = steps.iter().fold(current.clone(), |word, step| if word == current { step(&word) } else { word });
        if next == current || dot_or_empty(&next) {
            return current;
        }
        current = next;
    }
}

fn readings_by_fold(segment: &str, last: bool) -> Vec<Vec<String>> {
    let plain = readings(segment, last);
    folds(segment)
        .iter()
        .map(|fold| uniq(readings(&fold(segment), last).into_iter().chain(plain.iter().map(|reading| fold(reading.as_str())))))
        .collect()
}

fn has_sequence(segments: &[Vec<String>], names: &[&str]) -> bool {
    (0..segments.len()).any(|start| {
        names.iter().enumerate().all(|(offset, name)| segments.get(start + offset).is_some_and(|readings| readings.iter().any(|r| r == name)))
    })
}

fn claude_state(segments: &[Vec<String>]) -> bool {
    segments.iter().enumerate().any(|(index, readings)| {
        readings.iter().any(|r| r == ".claude")
            && segments.get(index + 1).is_some_and(|next| {
                next.iter().any(|name| CLAUDE_STATE.iter().any(|state| name == state || name.starts_with(&format!("{state}."))))
            })
    })
}

fn sample(name: &str) -> bool {
    SAMPLE_SUFFIXES.contains(&name.rsplit('.').next().unwrap_or(""))
}

fn dotenv(name: &str) -> bool {
    name == ".env"
        || name.strip_prefix(".env.").is_some_and(|rest| !SAMPLE_SUFFIXES.contains(&rest))
        || name.strip_suffix(".env").is_some_and(|stem| !sample(stem))
}

fn credential_file(name: &str) -> bool {
    CREDENTIAL_FILES.contains(&name)
        || KEY_FILE.is_match(name)
        || dotenv(name)
        || [".claude.json.", ".config.json.", ".credentials.json.", ".device-keys.json."].iter().any(|prefix| name.starts_with(prefix))
        || TFVARS.captures(name).is_some_and(|caps| !sample(caps.get(1).map_or("", |m| m.as_str())))
}

type SegmentReadings = (Vec<Vec<Vec<String>>>, Vec<Vec<String>>, Vec<Vec<String>>);
fn read_segments(segments: &[&str]) -> SegmentReadings {
    let last = segments.len().saturating_sub(1);
    let by_fold: Vec<Vec<Vec<String>>> = segments.iter().enumerate().map(|(index, segment)| readings_by_fold(segment, index == last)).collect();
    let all: Vec<Vec<String>> = by_fold.iter().map(|folds| uniq(folds.iter().flatten().cloned())).collect();
    let present: Vec<Vec<String>> = all
        .iter()
        .enumerate()
        .filter(|(index, _)| *index == last || !by_fold[*index].first().is_some_and(|first| first.iter().any(|r| only_marks(r))))
        .map(|(_, readings)| readings.clone())
        .collect();
    (by_fold, all, present)
}

fn names_of(path: &str) -> Vec<&str> {
    path.split(|c| c == '/' || (cfg!(windows) && c == '\\')).filter(|segment| !segment.is_empty()).collect()
}

fn overlong(segments: &[&str]) -> bool {
    segments.iter().any(|segment| segment.chars().count() > NAME_CAP)
}

fn names_credential(path: &str) -> bool {
    let segments = names_of(path);
    if overlong(&segments) {
        return true;
    }
    let (by_fold, all, present) = read_segments(&segments);
    let final_readings = all.last().cloned().unwrap_or_default();
    by_fold.iter().any(|folds| folds.iter().any(|readings| readings.len() > READINGS_CAP))
        || all.iter().any(|readings| readings.iter().any(|r| CREDENTIAL_DIRECTORIES.contains(&r.as_str())))
        || CREDENTIAL_SEQUENCES.iter().any(|sequence| has_sequence(&all, sequence) || has_sequence(&present, sequence))
        || claude_state(&all)
        || claude_state(&present)
        || final_readings.iter().any(|name| credential_file(name))
        || (final_readings.iter().any(|name| name == "config" || name.starts_with("config."))
            && all[..all.len().saturating_sub(1)].iter().any(|readings| readings.iter().any(|r| r.ends_with(".git"))))
}

fn variants(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let name = parts.last().copied().unwrap_or("");
    let dirs: Vec<String> = parts[..parts.len().saturating_sub(1)].iter().map(|s| s.to_string()).collect();
    let settled_dirs: Vec<String> = dirs.iter().filter(|dir| !only_marks(dir)).map(|dir| settle(dir, &transforms(false, false))).collect();
    let settled = settle(name, &transforms(false, true));
    let marked = only_marks(name)
        || only_marks(&settled)
        || (name.chars().count() <= NAME_CAP && readings(name, true).iter().any(|r| only_marks(r)));
    let kept = if marked { String::new() } else { settled };
    let join = |dirs: &[String], last: String| dirs.iter().cloned().chain(std::iter::once(last)).collect::<Vec<_>>().join("/");
    uniq([
        join(&dirs, kept.clone()),
        join(&dirs, unlock(name)),
        join(&dirs, undot(name)),
        join(&dirs, undot(&kept)),
        join(&settled_dirs, name.to_string()),
        join(&settled_dirs, kept.clone()),
        join(&settled_dirs, undot(&kept)),
    ])
    .into_iter()
    .filter(|variant| variant != path)
    .collect()
}

pub(crate) fn named_like_credentials(path: &str) -> bool {
    std::iter::once(path.to_string()).chain(variants(path)).any(|candidate| names_credential(&candidate))
}

const SECRET_STORES: [&str; 19] = [
    "deploy_key", "credentials.json", "application_default_credentials.json", "fish_variables", "htpasswd", ".htdigest", ".msmtprc",
    ".fetchmailrc", ".sentryclirc", ".dev.vars", ".secrets", ".vault-token", ".dockercfg", ".clasprc.json", ".transifexrc", ".databrickscfg",
    ".ftpconfig", ".remote-sync.json", ".wakatime.cfg",
];
static SECRET_STORE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)^(?:service[-_]account(?:[-_]?key)?\.json|serviceaccountkey\.json|client_secret_.+\.apps\.googleusercontent\.com\.json|ssh_host_(?:rsa|dsa|ecdsa|ed25519)_key|fishd\.[0-9a-f]{12})$")
        .expect("static regex")
});
static SECRET_STORE_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\.(?:dev\.vars\.|vault_pass)").expect("static regex"));
static SECRET_STORE_EXTENSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^(.*)\.(?:tfstate(?:\.\d+)?|kdbx|ovpn)$").expect("static regex"));
const CREDENTIAL_STORES: [[&str; 2]; 4] = [["git", "credentials"], ["gh", "hosts.yml"], ["gcloud", "credentials.db"], ["gcloud", "access_tokens.db"]];

fn secret_store(name: &str) -> bool {
    SECRET_STORES.contains(&name)
        || SECRET_STORE_NAME.is_match(name)
        || (SECRET_STORE_PREFIX.is_match(name) && !sample(name))
        || SECRET_STORE_EXTENSION.captures(name).is_some_and(|caps| !sample(caps.get(1).map_or("", |m| m.as_str())))
}

#[allow(dead_code)]
pub(crate) fn names_secret_store(path: &str) -> bool {
    std::iter::once(path.to_string())
        .chain(variants(path))
        .any(|candidate| readings_by_fold(names_of(&candidate).last().copied().unwrap_or(""), true).iter().flatten().any(|name| secret_store(name)))
}

fn ends_in_credential_store(present: &[Vec<String>]) -> bool {
    CREDENTIAL_STORES.iter().any(|store| present.len() >= store.len() && has_sequence(&present[present.len() - store.len()..], store))
}

#[allow(dead_code)]
pub(crate) fn names_credential_store(path: &str) -> bool {
    std::iter::once(path.to_string()).chain(variants(path)).any(|candidate| {
        let segments = names_of(&candidate);
        if overlong(&segments) {
            return true;
        }
        let last: Vec<String> = readings_by_fold(segments.last().copied().unwrap_or(""), true).into_iter().flatten().collect();
        if !CREDENTIAL_STORES.iter().any(|[_, file]| last.iter().any(|name| name == file)) {
            return false;
        }
        let (by_fold, _, present) = read_segments(&segments);
        by_fold.iter().any(|folds| folds.iter().any(|readings| readings.len() > READINGS_CAP)) || ends_in_credential_store(&present)
    })
}

const WIDE_PATH_BYTES: usize = 4096;
const PUNCTUATION_CAP: usize = 32;
const ANY_NAME: &str = "*";
const WIDE_FILES: &[&str] = &[
    ".authinfo", ".authinfo.gpg", ".b2_account_info", ".cdsapirc", ".cifs-credentials", ".copernicusmarine-credentials", ".credentials", ".cvspass",
    ".databricks-connect", ".dockerconfigjson", ".dropbox_uploader", ".ecmwfapirc", ".erlang.cookie", ".file_upload_token", ".ftppass", ".gist",
    ".gitcookies", ".google_authenticator", ".httr-oauth", ".ipsec.secrets", ".irodsa", ".mcpregistry_github_token", ".mcpregistry_registry_token",
    ".meteorsession", ".netrc.gpg", ".nexmorc", ".oauth_token", ".okta.yaml", ".p4tickets", ".passwd-s3fs", ".pull-secret", ".python-gitlab.cfg",
    ".quandl_apikey", ".rclone.conf", ".secret", ".secret.local", ".secrets.local.cue", ".session_ingress_token", ".smbcredentials",
    ".strongbox_identity", ".strongbox_keyring", ".testingbot", ".usqlpass", ".vast_api_key", ".vsce", ".werf_secret_key", ".zuliprc",
    ".gitlab-ci-local-variables.yml", ".powenv", ".rbenv-vars", ".renviron", ".runtimeconfig.json", ".valet-env.php", ".access-token",
    ".access_token", ".age-key", ".age_key", ".anthropic_api_key", ".api-key", ".api-keys", ".api-token", ".api_key", ".api_keys", ".api_token",
    ".apikey", ".apikeys", ".apitoken", ".auth-token", ".auth_token", ".authtoken", ".bearer_token", ".borg-passphrase", ".consul-token", ".cookie",
    ".cookie-secret", ".cookie_secret", ".cookies", ".cookies.txt", ".credential", ".creds", ".deploy-key", ".discord-token", ".discord_token",
    ".encryption-key", ".encryption_key", ".gh_token", ".github-token", ".github_token", ".gitlab-token", ".gitlab_token", ".gpg-passphrase",
    ".gpg_passphrase", ".hf-token", ".hf_token", ".jwt", ".jwt-secret", ".jwt_secret", ".keyfile", ".master-key", ".master_key", ".mnemonic",
    ".nomad-token", ".npm-token", ".npm_token", ".openai_api_key", ".pass", ".passphrase", ".passwd", ".password", ".passwords", ".private-key",
    ".private_key", ".privatekey", ".privkey", ".pypi-token", ".pypi_token", ".refresh_token", ".restic-password", ".restic_password",
    ".secret-key", ".secret_key", ".secret_key_base", ".secret_token", ".secretkey", ".session-secret", ".session_secret", ".slack-token",
    ".slack_token", ".ssh-key", ".ssh_key", ".token", ".tokens", ".vault-key", ".vault_key", ".vault_token",
];
const WIDE_RUNS: &[&[&str]] = &[
    &[".env"], &[".auth"], &[".cloudflared"], &[".credentials"], &[".garminconnect"], &[".garth"], &[".mcp-auth"], &[".near-credentials"],
    &[".nkeys"], &[".password-store"], &[".private_keys"], &[".secrets"], &[".starknet_accounts"], &[".ape", "accounts"],
    &[".appstoreconnect", "private_keys"], &[".aspnet", "dataprotection-keys"], &[".awsume", "cache"], &[".awsvault", "keys"],
    &[".balena", "secrets"], &[".bitcoin", "regtest", "wallets"], &[".bitcoin", "signet", "wallets"], &[".bitcoin", "testnet3", "wallets"],
    &[".bitcoin", "testnet4", "wallets"], &[".bitcoin", "wallets"], &[".brownie", "accounts"], &[".config", "anthropic", "credentials"],
    &[".config", "b2"], &[".config", "borg", "keys"], &[".config", "coursier", "credentials"], &[".config", "edgedb", "credentials"],
    &[".config", "soroban", "identity"], &[".config", "stellar", "identity"], &[".duckdb", "stored_secrets"], &[".electrum", "wallets"],
    &[".envs", ".production"], &[".ethereum", "keystore"], &[".fastlane", "spaceship"], &[".foundry", "keystores"], &[".idea", "httprequests"],
    &[".ipfs", "keystore"], &[".kimi-code", "credentials"], &[".kimi", "credentials"], &[".kimi", "mcp-oauth"], &[".local", "share", "keyrings"],
    &[".local", "share", "kwalletd"], &[".local", "share", "lpass"], &[".local", "share", "python_keyring"], &[".local", "share", "uv", "credentials"],
    &[".lotus", "keystore"], &[".lpass", "upload-fail"], &[".lpass", "upload-queue"], &[".oci", "sessions"], &[".passage", "store"],
    &[".r", "gargle", "gargle-oauth"], &[".soroban", "identity"], &[".stellar", "identity"], &[".step", "secrets"], &[".subversion", "auth"],
    &[".terminus", "cache", "tokens"], &[".tsh", "keys"], &[".vagrant", "machines"], &[".age", "key.txt"], &[".age", "keys.txt"],
    &[".android", "adbkey"], &[".ansible", "galaxy_token"], &[".apify", "auth.json"], &[".aptos", "config.yaml"], &[".augment", "session.json"],
    &[".balena", "token"], &[".bazaar", "authentication.conf"], &[".bitcoin", "wallet.dat"], &[".cache", "huggingface", "stored_tokens"],
    &[".cache", "huggingface", "token"], &[".camunda", "credentials"], &[".cassandra", "credentials"], &[".chef", "credentials"],
    &[".chef", "encrypted_data_bag_secret"], &[".chroma", "credentials"], &[".circleci", "cli.yml"], &[".claude", "daemon", "auth"],
    &[".claude", "hfi-auth.json"], &[".cloudsmith", "credentials.ini"], &[".codex", "auth.json"], &[".colima", "_lima", "_config", "user"],
    &[".composer", "auth.json"], &[".config", "age", "keys.txt"], &[".config", "aiven", "aiven-credentials.json"],
    &[".config", "breezy", "authentication.conf"], &[".config", "composer", "auth.json"], &[".config", "containers", "auth.json"],
    &[".config", "coursier", "credentials.properties"], &[".config", "dart", "pub-credentials.json"], &[".config", "dart", "pub-tokens.json"],
    &[".config", "dbxcli", "auth.json"], &[".config", "earthengine", "credentials"], &[".config", "github-copilot", "apps.json"],
    &[".config", "github-copilot", "hosts.json"], &[".config", "gopass", "age", "identities"], &[".config", "goreleaser", "gitea_token"],
    &[".config", "goreleaser", "github_token"], &[".config", "goreleaser", "gitlab_token"], &[".config", "gspread", "authorized_user.json"],
    &[".config", "helm", "registry", "config.json"], &[".config", "hub"], &[".config", "infracost", "credentials.yml"],
    &[".config", "io.datasette.llm", "keys.json"], &[".config", "itch", "butler_creds"], &[".config", "kaggle", "kaggle.json"],
    &[".config", "kopia", "repository.config.kopia-password"], &[".config", "onedrive", "refresh_token"], &[".config", "openstack", "secure.yaml"],
    &[".config", "planetscale", "access-token"], &[".config", "pypoetry", "auth.toml"], &[".config", "shodan", "api_key"],
    &[".config", "solana", "id.json"], &[".config", "sops", "age", "keys.txt"], &[".config", "storj", "uplink", "access.json"],
    &[".config", "tigervnc", "passwd"], &[".config", "tolgee", "authentication.json"], &[".config", "vastai", "vast_api_key"],
    &[".config", "xata", "credentials"], &[".continue", "auth.json"], &[".crc", "machines", "crc", "kubeadmin-password"],
    &[".cursor", "sdk", "auth.json"], &[".databricks", "token-cache.json"], &[".davfs2", "secrets"], &[".dbeaver", "credentials-config.json"],
    &[".dbt", "dbt_cloud.yml"], &[".dbt", "profiles.yml"], &[".doltcfg", "privileges.db"], &[".eclipse", "org.eclipse.equinox.security", "secure_storage"],
    &[".ecs", "credentials"], &[".ethereum", "geth", "jwtsecret"], &[".expo", "state.json"], &[".factory", "auth.encrypted"], &[".factory", "auth.json"],
    &[".factory", "auth.v2.file"], &[".gdrive", "token_v2.json"], &[".gemini", "mcp-oauth-tokens-v2.json"], &[".gemini", "mcp-oauth-tokens.json"],
    &[".gemini", "oauth_creds.json"], &[".gitlab-ci-local", "variables.yml"], &[".gradle", "develocity", "keys.properties"],
    &[".gradle", "enterprise", "keys.properties"], &[".gsutil", "credstore"], &[".gsutil", "credstore2"], &[".hermes", "auth.json"],
    &[".heroku", "credentials"], &[".huggingface", "token"], &[".idea", "http-client.private.env.json"], &[".jenkins", "credentials.xml"],
    &[".jfrog", "security", "security.yaml"], &[".kaggle", "access_token"], &[".kaggle", "access_token.txt"], &[".kaggle", "kaggle.json"],
    &[".lambda_cloud", "lambda_keys"], &[".lein", "credentials.clj"], &[".lein", "credentials.clj.gpg"], &[".lightning", "bitcoin", "hsm_secret"],
    &[".lima", "_config", "user"], &[".llm", "keys.json"], &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "admin.macaroon"],
    &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "chainnotifier.macaroon"], &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "invoice.macaroon"],
    &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "invoices.macaroon"], &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "macaroons.db"],
    &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "readonly.macaroon"], &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "router.macaroon"],
    &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "signer.macaroon"], &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "walletkit.macaroon"],
    &[".lnd", "data", "chain", ANY_NAME, ANY_NAME, "wallet.db"], &[".local", "share", "atuin", "key"], &[".local", "share", "atuin", "session"],
    &[".local", "share", "com.vercel.cli", "auth.json"], &[".local", "share", "gem", "credentials"], &[".local", "share", "kilo", "auth.json"],
    &[".local", "share", "opencode", "auth.json"], &[".local", "share", "opencode", "mcp-auth.json"], &[".local", "share", "pki", "nssdb", "key4.db"],
    &[".lotus", "token"], &[".lpass", "blob"], &[".lpass", "plaintext_key"], &[".lpass", "session_privatekey"], &[".lpass", "session_sessionid"],
    &[".lpass", "session_token"], &[".lpass", "session_uid"], &[".lpass", "trusted_id"], &[".lpass", "verify"],
    &[".m2", ".develocity", "keys.properties"], &[".m2", ".gradle-enterprise", "keys.properties"], &[".m2", "settings-security.xml"],
    &[".mlflow", "credentials"], &[".movement", "config.yaml"], &[".nasdaq", "data_link_apikey"], &[".netlify", "config.json"], &[".now", "auth.json"],
    &[".okta", "okta.yaml"], &[".openai", "auth.json"], &[".opencode", "auth.json"], &[".passage", "identities"], &[".pi", "agent", "auth.json"],
    &[".pki", "nssdb", "key4.db"], &[".puppetlabs", "token"], &[".qwen", "mcp-oauth-tokens.json"], &[".qwen", "oauth_creds.json"],
    &[".rye", "credentials"], &[".s3ql", "authinfo2"], &[".sauce", "credentials.yml"], &[".sbt", "1.0", "credentials.sbt"], &[".sbt", "credentials"],
    &[".sbt", "sonatype_central_credentials"], &[".sbt", "sonatype_credential"], &[".sbt", "sonatype_credentials"], &[".semgrep", "settings.yml"],
    &[".sevenbridges", "credentials"], &[".sfdx", "key.json"], &[".shodan", "api_key"], &[".snowflake", "connections.toml"], &[".ssb", "secret"],
    &[".supabase", "access-token"], &[".tccli", "default.credential"], &[".terminus", "cache", "session"], &[".tezos-client", "secret_keys"],
    &[".tilt-dev", "token"], &[".tolgee", "authentication.json"], &[".veracode", "credentials"], &[".vercel", "auth.json"], &[".vnc", "passwd"],
    &[".werf", "global_secret_key"], &[".wrangler", "config", "default.toml"], &[".config", "netlify", "config.json"], &[".config", "op", "config"],
    &[".config", "rclone", "rclone.conf"], &[".config", "stripe", "config.toml"], &[".fly", "config.yml"], &[".op", "config"],
    &[".local", "share", "python_keyring", "crypted_pass.cfg"], &[".local", "share", "python_keyring", "crypted_pyf_pass.cfg"],
    &[".local", "share", "python_keyring", "cryptfile_pass.cfg"], &[".local", "share", "python_keyring", "keyring_pass.cfg"],
    &[".local", "share", "python_keyring", "keyring_pyf_pass.cfg"], &[".subversion", "auth", "svn.simple"], &[".subversion", "auth", "svn.ssh"],
    &[".subversion", "auth", "svn.ssl.client-passphrase"], &[".vagrant", "machines", ANY_NAME, ANY_NAME, "private_key"],
    &[".vagrant", "machines", ANY_NAME, ANY_NAME, "sshkeyfile"],
];
const WIDE_GLOBS: &[&str] = &[
    "*-firebase-adminsdk-*.json", "*-recovery-codes.txt", "*.1pif", "*.1pux", "*.enpassdb", "*.ibak", "*.keychain-db", "*.macaroon", "*.psafe3",
    "*_accesskeys.csv", "*authkey_*.p8", "1password-credentials.json", "accesstokens.json", "authkey_*.p8", "authorized_user.json", "authtoken.secret",
    "aws/credentials", "backup-codes-*.txt", "cargo/credentials", "cargo/credentials.toml", "composer/auth.json", "config/containers/auth.json",
    "control_auth_cookie", "credentials-config.json", "ed25519_master_id_secret_key", "ed25519_signing_secret_key", "garmin_tokens.json",
    "gcloud-service-key.json", "gem/credentials", "gha-creds-*.json", "git-credentials", "hs_ed25519_secret_key", "hsm_secret", "identity.secret",
    "initialadminpassword", "intermediate_ca_key", "jupyterhub_cookie_secret", "msal_token_cache.bin", "msal_token_cache.json", "netrc",
    "oauth1_token.json", "oauth2_token.json", "passwd-s3fs", "pgpass", "pgpass.conf", "root_ca_key", "rootkey.csv", "rsa_key.p8", "secret_id_key",
    "secret_keys", "secret_onion_key", "secret_onion_key_ntor", "service-account-file.json", "service_principal_entries.bin",
    "service_principal_entries.json", "sops/age/keys.txt", "ssh_host_*_key", "ssh_user_ca_key", "subscriptionkey_*.p8", "token.pickle", "vault-token",
];
static VAULT_PASS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\.(?:ansible[-_])?vault[-_]?pass").expect("static regex"));
static SECRET_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.(?:env[-_]|envrc\.|secrets?\.|credentials?\.|session_ingress_token\.)").expect("static regex"));
static NOT_SECRET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.secrets\.baseline$|[-_.](?:example|sample|template|dist|defaults|schema)(?:[-_.]|$)").expect("static regex"));
static PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{M}\p{N}_-]").expect("static regex"));
static TEMP_COPY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.tmp\.(?:[0-9a-f]{8}|\d+\.[0-9a-f]{12})$").expect("static regex"));
static DOT_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|/)#*(?:_(?:BACKUP|BASE|LOCAL|REMOTE)_(?:[LR]CONFL_)?\d{2,})?\.").expect("static regex"));
static SAMPLE_GLOB_HIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[-_.])(?:example|sample|template|dist)(?:\.[^.]+)?$").expect("static regex"));
static STREAM_OR_TRAILING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r":|[. ](?:/|$)").expect("static regex"));

fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn compatible(text: &str) -> String {
    if text.is_ascii() { text.to_string() } else { unicode_fold(1, text) }
}

fn wide_spellings(name: &str) -> Vec<String> {
    let mut forms = vec![name.to_string(), compatible(name)];
    if !name.is_ascii() {
        forms.push(unicode_fold(2, name));
    }
    uniq(uniq(forms).into_iter().filter(|form| js_len(form) <= NAME_CAP).map(|form| fold(&form, true)))
}

fn too_long(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    js_len(path) > PATH_CAP || segments.len() > SEGMENT_CAP || segments.iter().any(|segment| js_len(segment) > NAME_CAP)
}

fn spelled_by_pattern(readings: &[String]) -> bool {
    readings.iter().any(|name| (VAULT_PASS.is_match(name) || SECRET_PREFIX.is_match(name)) && !NOT_SECRET.is_match(name))
}

fn listed_wide(path: &str) -> bool {
    if path.len() > WIDE_PATH_BYTES || path.split('/').any(|segment| js_len(segment) > NAME_CAP) {
        return false;
    }
    if !(compatible(path).split(['/', '\\', ':']).any(|segment| segment.starts_with('.')) || DOT_NAME.is_match(path)) {
        return false;
    }
    let expand = !too_long(path);
    let readings: Vec<Vec<String>> = path
        .split('/')
        .map(|segment| {
            let mut forms = vec![segment.to_string()];
            if expand && PUNCTUATION.find_iter(segment).count() <= PUNCTUATION_CAP {
                forms.push(TEMP_COPY.replace(segment, "").into_owned());
                forms.extend(variants(segment));
            }
            uniq(uniq(forms).iter().flat_map(|form| wide_spellings(form)))
        })
        .collect();
    readings.iter().enumerate().any(|(start, names)| {
        names.iter().any(|name| WIDE_FILES.contains(&name.as_str()))
            || spelled_by_pattern(names)
            || names.iter().any(|name| {
                WIDE_RUNS.iter().filter(|run| run[0] == name).any(|run| {
                    run.iter().enumerate().all(|(offset, step)| {
                        if *step == ANY_NAME { start + offset < readings.len() } else { readings.get(start + offset).is_some_and(|at| at.iter().any(|r| r == step)) }
                    })
                })
            })
    })
}

fn without_stream(name: &str) -> &str {
    name.split(':').next().unwrap_or("").trim_end_matches(['.', ' '])
}

fn on_wide_list(path: &str) -> bool {
    listed_wide(path)
        || (STREAM_OR_TRAILING.is_match(path)
            && listed_wide(&path.split('/').map(without_stream).filter(|name| !name.is_empty()).collect::<Vec<_>>().join("/")))
}

fn plain_readings(name: &str) -> Vec<String> {
    uniq(readings_by_fold(name, false).into_iter().flatten())
}

fn glob_pattern(globs: &[&str]) -> Regex {
    let alternatives: Vec<String> = globs.iter().map(|glob| glob.split('*').map(regex::escape).collect::<Vec<_>>().join(".+")).collect();
    Regex::new(&format!("(?s)^(?:{})$", alternatives.join("|"))).expect("glob pattern")
}

struct GlobScreen {
    entries: Vec<(Vec<&'static str>, Regex)>,
    any_last: Regex,
    hint: Regex,
}

static GLOB_SCREEN: LazyLock<GlobScreen> = LazyLock::new(|| {
    let split: Vec<(Vec<&'static str>, &'static str)> = WIDE_GLOBS
        .iter()
        .map(|glob| {
            let mut parts: Vec<&'static str> = glob.split('/').collect();
            let last = parts.pop().unwrap_or("");
            (parts, last)
        })
        .collect();
    let lasts: Vec<&str> = split.iter().map(|(_, last)| *last).collect();
    let hint = lasts
        .iter()
        .map(|last| last.split(['*', '.']).fold("", |longest, piece| if piece.len() > longest.len() { piece } else { longest }))
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("|");
    GlobScreen {
        entries: split.into_iter().map(|(folders, last)| (folders, glob_pattern(&[last]))).collect(),
        any_last: glob_pattern(&lasts),
        hint: Regex::new(&hint).expect("glob hint"),
    }
});

fn matches_wide_glob(path: &str) -> bool {
    let screen = &*GLOB_SCREEN;
    let name = &path[path.rfind(['/', '\\']).map_or(0, |at| at + 1)..];
    if js_len(name) > NAME_CAP || (name.is_ascii() && !screen.hint.is_match(&name.to_lowercase())) {
        return false;
    }
    let hits: Vec<String> = plain_readings(name).into_iter().filter(|reading| screen.any_last.is_match(reading) && !SAMPLE_GLOB_HIT.is_match(reading)).collect();
    if hits.is_empty() {
        return false;
    }
    let matched: Vec<&Vec<&str>> =
        screen.entries.iter().filter(|(_, last)| hits.iter().any(|hit| last.is_match(hit))).map(|(folders, _)| folders).collect();
    if matched.iter().any(|folders| folders.is_empty()) {
        return true;
    }
    let deepest = matched.iter().map(|folders| folders.len()).max().unwrap_or(0);
    let parents: Vec<&str> = path.split(['/', '\\']).collect();
    let parents = &parents[..parents.len() - 1];
    let folders: Vec<Vec<String>> =
        parents[parents.len().saturating_sub(deepest)..].iter().map(|folder| if js_len(folder) > NAME_CAP { Vec::new() } else { plain_readings(folder) }).collect();
    matched.iter().any(|wanted| {
        wanted.len() <= folders.len()
            && wanted.iter().enumerate().all(|(index, folder)| folders[folders.len() - wanted.len() + index].iter().any(|reading| reading == folder))
    })
}

#[allow(dead_code)]
pub(crate) fn named_like_secrets(path: &str) -> bool {
    on_wide_list(path) || matches_wide_glob(path)
}

const PATH_CAP: usize = 4096;
const SEGMENT_CAP: usize = 256;
const RESERVED: [char; 8] = ['\\', ':', '*', '?', '"', '<', '>', '|'];

static IGNORABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Default_Ignorable_Code_Point}").expect("static regex"));

fn marked_spellings(path: &str) -> Option<Vec<String>> {
    let segments: Vec<&str> = path.split('/').collect();
    let last = segments.len() - 1;
    let read: Vec<(Vec<String>, bool)> = segments
        .iter()
        .enumerate()
        .map(|(index, segment)| {
            let readings = readings_with(segment, index == last, index == last);
            let absent_too = index != last && readings.iter().any(|r| only_marks(r));
            (readings, absent_too)
        })
        .collect();
    if read.iter().all(|(readings, absent_too)| readings.len() == 1 && !absent_too) {
        return Some(Vec::new());
    }
    let mut combos: Vec<Vec<String>> = vec![Vec::new()];
    for (readings, absent_too) in &read {
        if readings.len() > READINGS_CAP {
            return None;
        }
        let mut next: Vec<Vec<String>> = Vec::new();
        for combo in &combos {
            for reading in readings {
                let mut grown = combo.clone();
                grown.push(reading.clone());
                next.push(grown);
            }
            if *absent_too {
                next.push(combo.clone());
            }
        }
        if next.len() > READINGS_CAP {
            return None;
        }
        combos = next;
    }
    Some(uniq(combos.into_iter().map(|combo| combo.join("/"))).into_iter().filter(|spelling| spelling != path).collect())
}

fn plausible(spelling: &str, name: &str) -> bool {
    let count = |text: &str, c: char| text.chars().filter(|&x| x == c).count();
    !dot_or_empty(spelling)
        && !spelling.contains('/')
        && spelling.encode_utf16().count() <= NAME_CAP
        && RESERVED.iter().all(|&c| count(spelling, c) <= count(name, c))
}

fn unicode_fold(kind: usize, text: &str) -> String {
    let visible = IGNORABLE.replace_all(text, "").into_owned();
    match kind {
        0 => visible,
        1 => crate::unicode_norm::nfkc(&visible),
        _ => {
            let folded = crate::unicode_norm::nfkd(&visible)
                .to_lowercase()
                .to_uppercase()
                .to_lowercase()
                .replace("i\u{307}", "i")
                .replace('\u{3c2}', "\u{3c3}");
            crate::unicode_norm::nfc(&folded)
        }
    }
}

fn folded_spellings(path: &str) -> Vec<String> {
    if path.is_ascii() {
        return Vec::new();
    }
    let segments: Vec<&str> = path.split('/').collect();
    uniq((0..3).map(|kind| {
        segments
            .iter()
            .map(|segment| {
                let spelled = unicode_fold(kind, segment);
                if spelled != *segment && plausible(&spelled, segment) { spelled } else { segment.to_string() }
            })
            .collect::<Vec<_>>()
            .join("/")
    }))
    .into_iter()
    .filter(|spelling| spelling != path)
    .collect()
}

pub(crate) fn spellings(path: &str) -> Option<Vec<String>> {
    let segments: Vec<&str> = path.split('/').collect();
    if path.encode_utf16().count() > PATH_CAP || segments.len() > SEGMENT_CAP || segments.iter().any(|s| s.encode_utf16().count() > NAME_CAP) {
        return None;
    }
    let marked = marked_spellings(path)?;
    let folded = folded_spellings(path);
    if folded.is_empty() {
        return Some(marked);
    }
    let mut further: Vec<String> = Vec::new();
    for spelling in &folded {
        further.extend(marked_spellings(spelling)?);
    }
    Some(uniq(marked.into_iter().chain(folded).chain(further)).into_iter().filter(|spelling| spelling != path).collect())
}

#[cfg(test)]
mod tests {
    use super::named_like_credentials as named;
    use super::{named_like_secrets, names_credential_store, names_secret_store};

    #[test]
    fn credential_names() {
        for path in [".env", "app/.env.local", "prod.env", "id_rsa", "keys/server.pem", ".ssh/known_hosts", "deploy/.aws/config",
            "x/.git/config", ".netrc", "secrets.yaml", ".env.bak", "#.env#", ".claude/settings.json", "infra/prod.tfvars", ".npmrc~"] {
            assert!(named(path), "{path}");
        }
        for path in ["README.md", "src/main.rs", ".env.example", "config/app.yaml", "docs/environment.md", "example.tfvars"] {
            assert!(!named(path), "{path}");
        }
    }

    #[test]
    fn secret_store_names() {
        for path in [".clasprc.json", "deploy/.htdigest", "conf/htpasswd", "x/.vault-token", "service-account-key.json", "ssh_host_ed25519_key",
            "fishd.0123456789ab", ".vault_pass", "infra/prod.tfstate", "infra/prod.tfstate.3", "vpn/home.ovpn", "db.kdbx", ".dev.vars.prod",
            "a/.dockercfg.bak", "#.msmtprc#", "/Users/me/.config/gcloud/application_default_credentials.json"] {
            assert!(names_secret_store(path), "{path}");
        }
        for path in ["README.md", "prod.tfstate.example", ".dev.vars.example", "credentials.json.d/readme", "service_account.py"] {
            assert!(!names_secret_store(path), "{path}");
        }
    }

    #[test]
    fn credential_store_paths() {
        for path in ["/home/me/.config/git/credentials", "xdg/gh/hosts.yml", "gcloud/credentials.db", "a/b/gcloud/access_tokens.db", "gcloud/access_tokens.db~"] {
            assert!(names_credential_store(path), "{path}");
        }
        for path in ["credentials.db", "gh/hosts.yaml", "git/credentials/readme", "gcloud/other/access_tokens.db"] {
            assert!(!names_credential_store(path), "{path}");
        }
    }

    #[test]
    fn wide_secret_names() {
        for path in [".cookies.txt", "ci/.gitlab-ci-local-variables.yml", "home/.okta.yaml", "app/.runtimeconfig.json", ".config/storj/uplink/access.json",
            "u/.kaggle/access_token.txt", "accesstokens.json", ".config/aiven/aiven-credentials.json", "h/.config/github-copilot/apps.json",
            ".codex/auth.json", ".config/pypoetry/auth.toml", ".tolgee/authentication.json", "authorized_user.json", "vault/x.1pif", "me.keychain-db",
            "a/.lnd/data/chain/bitcoin/mainnet/admin.macaroon", ".bitcoin/wallets/w1", "home/aws/credentials", "my-firebase-adminsdk-x1.json",
            ".env-local", ".ansible-vault-pass", "ssh_host_rsa_key", ".gitcookies.bak", ".zuliprc:stream"] {
            assert!(named_like_secrets(path), "{path}");
        }
        for path in ["access.json", "apps.json", "auth.json", "src/auth.toml", "credentials", "x.example.1pif", ".env-sample", ".secrets.baseline",
            "docs/lnd-notes.txt", "README.md", ".gitignore"] {
            assert!(!named_like_secrets(path), "{path}");
        }
    }
}
