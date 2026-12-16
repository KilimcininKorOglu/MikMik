use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::shell_complete::ScanCache;

pub(super) const MAX_ROWS: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ArgRow {
    pub value: String,
    pub description: String,
    pub is_final: bool,
    pub append_space: bool,
    pub path: Option<String>,
}

impl ArgRow {
    pub fn new(value: impl Into<String>, description: impl Into<String>, is_final: bool) -> Self {
        ArgRow { value: value.into(), description: description.into(), is_final, append_space: true, path: None }
    }
}

pub(super) fn split(text: &str) -> Option<(&str, Vec<&str>, &str)> {
    let rest = text.strip_prefix('/')?;
    let (command, args) = rest.split_once(' ')?;
    let mut words: Vec<&str> = args.split(char::is_whitespace).filter(|word| !word.is_empty()).collect();
    let typed = if args.is_empty() || args.ends_with(char::is_whitespace) { "" } else { words.pop().unwrap_or("") };
    Some((command, words, typed))
}

pub(super) fn replacement(command: &str, finished: &[&str], typed: &str, row: &ArgRow) -> (String, bool) {
    if let Some(path) = &row.path {
        return (format!("/{command} {path}/"), false);
    }
    let ends = row.is_final || row.value.to_lowercase() == typed.to_lowercase();
    let space = !ends && row.append_space;
    let head = std::iter::once(format!("/{command}")).chain(finished.iter().map(|word| word.to_string())).collect::<Vec<_>>().join(" ");
    (format!("{head} {}{}", row.value, if space { " " } else { "" }), ends)
}

const SCAN_LIMIT: usize = 5000;
const DIRECTORY_ROWS: usize = 10;

pub(super) fn directories(cache: &mut ScanCache<String>, args: &str, cwd: &Path) -> Vec<ArgRow> {
    let resolved = super::cd_command::expand(args, cwd);
    let (directory, prefix) = if args.ends_with('/') || args.ends_with(std::path::MAIN_SEPARATOR) {
        (resolved, String::new())
    } else {
        let parent = resolved.parent().map_or_else(|| resolved.clone(), Path::to_path_buf);
        (parent, args.rsplit(['/', std::path::MAIN_SEPARATOR]).next().unwrap_or(args).to_lowercase())
    };
    cache
        .get(&directory, folders)
        .into_iter()
        .filter(|name| name.to_lowercase().starts_with(&prefix))
        .take(DIRECTORY_ROWS)
        .map(|name| ArgRow {
            path: Some(directory.join(&name).display().to_string()),
            value: format!("{name}/"),
            description: "directory".into(),
            is_final: false,
            append_space: false,
        })
        .collect()
}

fn folders(directory: &Path) -> std::io::Result<Vec<String>> {
    Ok(std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| !name.starts_with('.'))
        .take(SCAN_LIMIT)
        .collect())
}

static UNTYPABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}]").expect("static regex")
});

pub(super) fn matching(rows: Vec<ArgRow>, typed: &str) -> Vec<ArgRow> {
    let lower = typed.to_lowercase();
    let rows: Vec<ArgRow> =
        rows.into_iter().filter(|row| row.value.to_lowercase().starts_with(&lower) && !UNTYPABLE.is_match(&row.value)).collect();
    if rows.iter().all(|row| row.is_final && row.value == typed) {
        return Vec::new();
    }
    rows
}

pub(super) fn one_word(values: Vec<(String, String)>, finished: &[&str], typed: &str) -> Vec<ArgRow> {
    if !finished.is_empty() {
        return Vec::new();
    }
    matching(values.into_iter().map(|(value, description)| ArgRow::new(value, description, true)).collect(), typed)
}

pub(super) struct McpServer<'a> {
    pub name: &'a str,
    pub status: &'a str,
    pub unconfigured: bool,
}

const MCP_ACTIONS: [(&str, &str); 3] =
    [("reconnect", "Reconnect a server"), ("enable", "Turn a server on"), ("disable", "Turn a server off")];

pub(super) fn mcp(finished: &[&str], typed: &str, servers: &[McpServer]) -> Vec<ArgRow> {
    let Some((action, words)) = finished.split_first() else {
        return matching(MCP_ACTIONS.iter().map(|(value, description)| ArgRow::new(*value, *description, false)).collect(), typed);
    };
    if !MCP_ACTIONS.iter().any(|(value, _)| value == action) {
        return Vec::new();
    }
    let enable = *action == "enable";
    let mut rows: Vec<ArgRow> = servers
        .iter()
        .filter(|server| {
            server.name != crate::mcp::IDE_SERVER
                && server.name != "all"
                && server.name == server.name.split_whitespace().collect::<Vec<_>>().join(" ")
                && (server.status == "disabled") == enable
        })
        .map(|server| {
            let description = match server.status {
                "failed" if !server.unconfigured => "failed",
                "needs-auth" => "needs sign-in",
                _ => "",
            };
            ArgRow::new(server.name, description, true)
        })
        .collect();
    rows.push(ArgRow::new("all", if *action == "reconnect" { "Servers that failed or need sign-in" } else { "" }, true));
    let lead: String = words.iter().map(|word| format!("{word} ")).collect();
    matching(rows, &format!("{lead}{typed}"))
        .into_iter()
        .filter_map(|mut row| {
            row.value = row.value.strip_prefix(lead.as_str())?.to_string();
            Some(row)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(rows: &[ArgRow]) -> Vec<&str> {
        rows.iter().map(|row| row.value.as_str()).collect()
    }

    #[test]
    fn split_reads_finished_words_and_the_word_being_typed() {
        assert_eq!(split("/mcp enable my se"), Some(("mcp", vec!["enable", "my"], "se")));
        assert_eq!(split("/mcp enable "), Some(("mcp", vec!["enable"], "")));
        assert_eq!(split("/mcp "), Some(("mcp", vec![], "")));
        assert_eq!(split("/mcp"), None);
    }

    #[test]
    fn a_final_row_ends_the_command_and_a_partial_one_leaves_a_space() {
        let row = ArgRow::new("red", "", true);
        assert_eq!(replacement("color", &[], "r", &row), ("/color red".to_string(), true));
        let action = ArgRow::new("reconnect", "Reconnect a server", false);
        assert_eq!(replacement("mcp", &[], "rec", &action), ("/mcp reconnect ".to_string(), false));
        assert_eq!(replacement("mcp", &[], "RECONNECT", &action), ("/mcp reconnect".to_string(), true));
        let key = ArgRow { append_space: false, ..ArgRow::new("theme=", "", false) };
        assert_eq!(replacement("config", &[], "th", &key), ("/config theme=".to_string(), false));
    }

    #[test]
    fn a_one_word_list_hides_once_its_value_is_typed_exactly() {
        let colors = || ["red", "blue"].iter().map(|value| (value.to_string(), String::new())).collect::<Vec<_>>();
        assert_eq!(values(&one_word(colors(), &[], "r")), ["red"]);
        assert!(one_word(colors(), &[], "red").is_empty());
        assert_eq!(values(&one_word(colors(), &[], "RED")), ["red"]);
        assert!(one_word(colors(), &["red"], "").is_empty());
    }

    #[test]
    fn mcp_offers_the_servers_each_action_applies_to() {
        let servers = [
            McpServer { name: "github", status: "connected", unconfigured: false },
            McpServer { name: "linear", status: "failed", unconfigured: false },
            McpServer { name: "notion", status: "needs-auth", unconfigured: false },
            McpServer { name: "old", status: "disabled", unconfigured: false },
            McpServer { name: "bare", status: "failed", unconfigured: true },
            McpServer { name: "ide", status: "connected", unconfigured: false },
            McpServer { name: "my  box", status: "connected", unconfigured: false },
        ];
        assert_eq!(values(&mcp(&[], "", &servers)), ["reconnect", "enable", "disable"]);
        assert!(mcp(&[], "", &servers).iter().all(|row| !row.is_final));
        let reconnect = mcp(&["reconnect"], "", &servers);
        assert_eq!(values(&reconnect), ["github", "linear", "notion", "bare", "all"]);
        let described: Vec<&str> = reconnect.iter().map(|row| row.description.as_str()).collect();
        assert_eq!(described, ["", "failed", "needs sign-in", "", "Servers that failed or need sign-in"]);
        assert!(reconnect.iter().all(|row| row.is_final));
        assert_eq!(values(&mcp(&["enable"], "", &servers)), ["old", "all"]);
        assert_eq!(mcp(&["disable"], "a", &servers).last().map(|row| row.description.as_str()), Some(""));
        assert!(mcp(&["restart"], "", &servers).is_empty());
        assert!(mcp(&["enable"], "all", &servers).is_empty());
    }

    #[test]
    fn mcp_completes_a_spaced_server_name_word_by_word() {
        let servers = [McpServer { name: "my box", status: "connected", unconfigured: false }];
        assert_eq!(values(&mcp(&["reconnect"], "my", &servers)), ["my box"]);
        assert_eq!(values(&mcp(&["reconnect", "my"], "b", &servers)), ["box"]);
        let (line, ends) = replacement("mcp", &["reconnect", "my"], "b", &mcp(&["reconnect", "my"], "b", &servers)[0]);
        assert_eq!((line.as_str(), ends), ("/mcp reconnect my box", true));
    }

    #[test]
    fn add_dir_and_cd_offer_the_folders_the_path_names_and_taking_one_writes_its_path() {
        let root = std::env::temp_dir().join(format!("arg-dirs-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
        for dir in ["src", "Scripts", "site/pages", ".secret"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("setup.py"), "").unwrap();
        let cache = &mut ScanCache::default();
        let mut shown = values(&directories(cache, "s", &root)).into_iter().map(str::to_string).collect::<Vec<_>>();
        shown.sort();
        assert_eq!(shown, ["Scripts/", "site/", "src/"]);
        assert!(directories(cache, "s", &root).iter().all(|row| row.description == "directory" && !row.is_final));
        assert!(directories(cache, ".s", &root).is_empty());
        let pages = directories(cache, "site/", &root);
        assert_eq!(values(&pages), ["pages/"]);
        assert_eq!(values(&directories(cache, "./site/p", &root)), ["pages/"]);
        let (line, ends) = replacement("cd", &[], "site/", &pages[0]);
        assert_eq!((line, ends), (format!("/cd {}/", root.join("site").join("pages").display()), false));
        assert!(directories(cache, "nope/", &root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_scan_is_kept_and_a_missing_folder_stays_empty_until_its_wait_ends() {
        let root = std::env::temp_dir().join(format!("arg-scan-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("one")).unwrap();
        let cache = &mut ScanCache::default();
        assert_eq!(values(&directories(cache, "./", &root)), ["one/"]);
        std::fs::create_dir_all(root.join("two")).unwrap();
        assert_eq!(values(&directories(cache, "./", &root)), ["one/"], "the first scan is kept");
        assert!(directories(cache, "late/", &root).is_empty());
        std::fs::create_dir_all(root.join("late").join("inner")).unwrap();
        assert!(directories(cache, "late/", &root).is_empty(), "a missing folder stays empty while its wait runs");
        let mut fresh = ScanCache::default();
        assert_eq!(values(&directories(&mut fresh, "late/", &root)), ["inner/"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
