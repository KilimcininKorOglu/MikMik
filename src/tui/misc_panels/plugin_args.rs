use std::path::Path;

use super::plugin::{Action, Opened, Plugin};

const INSTALL_USAGE: &str = "/plugin install <plugin> --marketplace <source>";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum Args {
    Menu,
    Help,
    List(Option<bool>),
    Install { plugin: Option<String>, marketplace: Option<String> },
    InstallFromSource { plugin: String, source: String },
    UsageError(String),
    Manage,
    Stats,
    Directory(Option<String>),
    Uninstall(Option<String>),
    Enable(Option<String>),
    Disable(Option<String>),
    Configure(Option<String>),
    Validate(Option<String>),
    Tag(Tag),
    Marketplace(Option<Market>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) struct Tag {
    pub path: Option<String>,
    pub push: bool,
    pub dry_run: bool,
    pub force: bool,
    pub unknown_flag: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum Market {
    Add(String),
    Remove(String),
    Update(String),
    List,
}

impl Args {
    pub(in crate::tui) fn changes_nothing(&self) -> bool {
        matches!(self, Args::Help | Args::List(_) | Args::Menu | Args::UsageError(_) | Args::Marketplace(None | Some(Market::List)))
    }
}

pub(in crate::tui) fn parse(args: &str) -> Args {
    let args = args.trim();
    if args.is_empty() {
        return Args::Menu;
    }
    let words: Vec<&str> = args.split_whitespace().collect();
    let word = |at: usize| words.get(at).map(|word| word.to_string());
    let rest = |from: usize| Some(words.get(from..).unwrap_or_default().join(" ")).filter(|text| !text.is_empty());
    match words[0].to_lowercase().as_str() {
        "help" | "--help" | "-h" => Args::Help,
        "list" | "ls" => Args::List(words[1..].iter().find(|word| matches!(**word, "--enabled" | "--disabled")).map(|filter| *filter == "--enabled")),
        "install" | "i" => {
            if let Some(source) = install_from_source(&words[1..]) {
                return source;
            }
            let Some(target) = words.get(1).copied() else { return Args::Install { plugin: None, marketplace: None } };
            if let Some(at) = target.rfind('@').filter(|at| *at > 0) {
                return Args::Install { plugin: Some(target[..at].to_string()), marketplace: Some(target[at + 1..].to_string()) };
            }
            let url_like = ["http://", "https://", "file://"].iter().any(|scheme| target.starts_with(scheme))
                || target.contains('/')
                || target.contains('\\');
            if !target.starts_with('@') && url_like {
                Args::Install { plugin: None, marketplace: Some(target.to_string()) }
            } else {
                Args::Install { plugin: Some(target.to_string()), marketplace: None }
            }
        }
        "manage" => Args::Manage,
        "stats" if crate::commands::listed_skill("skill-doctor") => Args::Stats,
        "directory" | "search" if crate::claudeai_plugins::directory_built_in() => Args::Directory(rest(1)),
        "uninstall" => Args::Uninstall(word(1)),
        "enable" => Args::Enable(word(1)),
        "disable" => Args::Disable(word(1)),
        "configure" | "config" => Args::Configure(word(1)),
        "validate" => Args::Validate(rest(1)),
        "tag" => {
            let flags: Vec<&str> = words[1..].iter().copied().filter(|word| word.starts_with('-')).collect();
            let plain: Vec<&str> = words[1..].iter().copied().filter(|word| !word.starts_with('-')).collect();
            let unknown_flag = flags
                .iter()
                .find(|flag| !matches!(**flag, "--push" | "--dry-run" | "--force" | "-f"))
                .or_else(|| plain.get(1))
                .map(|word| word.to_string());
            Args::Tag(Tag {
                path: plain.first().map(|path| path.to_string()),
                push: flags.contains(&"--push"),
                dry_run: flags.contains(&"--dry-run"),
                force: flags.contains(&"--force") || flags.contains(&"-f"),
                unknown_flag,
            })
        }
        "marketplace" | "market" => {
            let target = words.get(2..).unwrap_or_default().join(" ");
            Args::Marketplace(match words.get(1).map(|word| word.to_lowercase()).as_deref() {
                Some("add") => Some(Market::Add(target)),
                Some("remove" | "rm") => Some(Market::Remove(target)),
                Some("update") => Some(Market::Update(target)),
                Some("list") => Some(Market::List),
                _ => None,
            })
        }
        _ => Args::Menu,
    }
}

fn install_from_source(words: &[&str]) -> Option<Args> {
    let at = words.iter().position(|word| *word == "--marketplace" || word.starts_with("--marketplace="))?;
    let inline = words[at] != "--marketplace";
    let source = if inline { Some(&words[at]["--marketplace=".len()..]) } else { words.get(at + 1).copied() };
    let plugins: Vec<&str> = words
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != at && (inline || *index != at + 1))
        .map(|(_, word)| *word)
        .collect();
    let error = match (source, plugins.as_slice()) {
        (None | Some(""), _) => format!("--marketplace needs a marketplace source (owner/repo or a URL). Usage: {INSTALL_USAGE}"),
        (Some(source), _) if source.starts_with('-') => {
            format!("--marketplace needs a marketplace source (owner/repo or a URL). Usage: {INSTALL_USAGE}")
        }
        (Some(source), [plugin]) if !plugin.starts_with('-') => {
            if plugin.rfind('@').is_some_and(|at| at > 0) {
                format!("Name the marketplace once: <plugin>@<marketplace>, or {INSTALL_USAGE}")
            } else {
                return Some(Args::InstallFromSource { plugin: plugin.to_string(), source: source.to_string() });
            }
        }
        _ => format!("--marketplace needs exactly one plugin name. Usage: {INSTALL_USAGE}"),
    };
    Some(Args::UsageError(error))
}

pub(in crate::tui) fn open(args: &str, from_link: bool, composer_line: Option<&str>, cwd: &Path, model: &str) -> Opened {
    let done = |result: String| Opened::Done { result: Some(result), reload: false };
    let panel = || Plugin::with_session(cwd, model);
    let typed_here = !from_link
        && composer_line.and_then(|s| s.trim_end().strip_suffix(args)).is_some_and(|prefix| prefix.ends_with(' '))
        && !crate::config::bare_session() && !crate::config::safe_mode() && !crate::config::restricted()
        && !crate::bg_env::user_delegated_session();
    let installed = |text: String, reload: bool| {
        if !reload {
            return done(text);
        }
        done(typed_install_text(text, crate::localcmd::reload_plugins_text(cwd, "", false), super::plugin::trust_message()))
    };
    if let Some(address) = crate::plugin_market::typed::address(args) {
        if from_link { return done("A link can't fill in /plugin install with a git address. Type it yourself.".into()); }
        if typed_here {
            let (text, reload) = crate::plugin_market::typed::install(address);
            return installed(text, reload);
        }
    }
    if let Some(id) = crate::plugin_market::typed::plugin_id(args).filter(|_| typed_here) {
        if crate::plugin_npm::spec(id).is_none() {
            return match crate::plugin_market::typed::install_id(id) {
                crate::plugin_market::typed::ById::Done(text, reload) => installed(text, reload),
                crate::plugin_market::typed::ById::Details => {
                    let (name, market) = id.rsplit_once('@').unwrap_or((id, ""));
                    panel().with_details_note(crate::plugin_market::typed::NOT_IN_SETTINGS).browse_target(market, Some(name))
                }
            };
        }
    }
    match parse(args) {
        Args::Help | Args::Marketplace(None) => Opened::Done { result: None, reload: false },
        Args::UsageError(message) => done(message),
        Args::Validate(path) => done(crate::plugin_validate::panel_text(cwd, path.as_deref())),
        Args::Tag(tag) => done(tag_text(&tag, cwd)),
        Args::List(filter) => done(crate::plugin_market::panel_list_text(filter)),
        Args::Marketplace(Some(Market::List)) => done(crate::plugin_list::panel_marketplaces_text()),
        Args::Install { plugin: Some(plugin), marketplace: Some(market) }
            if crate::plugin_npm::spec(&format!("{plugin}@{market}")).is_some() =>
        {
            done(npm_install(&format!("{plugin}@{market}")))
        }
        Args::Install { plugin, marketplace: Some(market) } => panel().browse_target(&market, plugin.as_deref()),
        Args::Install { plugin, marketplace: None } => panel().discover_target(plugin.as_deref(), None),
        Args::Directory(query) => panel().discover_target(None, query.as_deref()),
        Args::InstallFromSource { plugin, source } => panel().confirm_add(&source, Some(plugin), false),
        Args::Manage => panel().installed_target(None, None),
        Args::Uninstall(plugin) => panel().installed_target(plugin.as_deref(), Some(Action::Uninstall)),
        Args::Enable(plugin) => panel().installed_target(plugin.as_deref(), Some(Action::Enable)),
        Args::Disable(plugin) => panel().installed_target(plugin.as_deref(), Some(Action::Disable)),
        Args::Configure(plugin) => panel().installed_target(plugin.as_deref(), Some(Action::Configure)),
        Args::Stats => Opened::Panel(Plugin::stats(cwd, model)),
        Args::Marketplace(Some(Market::Add(target))) if !target.is_empty() && from_link => panel().confirm_add(&target, None, true),
        Args::Marketplace(Some(Market::Add(target))) => panel().add_prompt(target),
        Args::Marketplace(Some(Market::Remove(target))) => panel().markets_target(&target, false),
        Args::Marketplace(Some(Market::Update(target))) => panel().markets_target(&target, true),
        Args::Menu => Opened::Panel(panel()),
    }
}

fn typed_install_text(install: String, reloaded: String, trust: Option<String>) -> String {
    [Some(install), Some(reloaded), trust].into_iter().flatten().filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n")
}

fn npm_install(arg: &str) -> String {
    if let Some((message, _)) = crate::plugin_npm::install_refusal(arg) {
        return format!("\u{2718} {message}");
    }
    let Some(spec) = crate::plugin_npm::spec(arg) else { return format!("\u{2718} Invalid npm plugin spec: {arg}") };
    match crate::plugin_npm::install(&spec, "user") {
        Ok((_, message)) => format!("\u{2714} {message}. Plugin is now active."),
        Err((message, _)) => format!("\u{2718} {message}"),
    }
}

const TAG_USAGE: &str = "Usage: /plugin tag [path] [--push] [--dry-run] [-f|--force]

Create a {name}--v{version} git tag for the plugin at <path> (default: .).
Validates plugin.json and any enclosing marketplace entry agree on the version.

For -m/--message and --remote, use the CLI: claude plugin tag --help";

fn tag_text(tag: &Tag, cwd: &Path) -> String {
    if let Some(flag) = &tag.unknown_flag {
        return if flag == "--help" || flag == "-h" { TAG_USAGE.to_string() } else { format!("\u{2718} Unexpected argument \"{flag}\".\n\n{TAG_USAGE}") };
    }
    crate::plugin_tag::panel_text(&cwd.join(tag.path.as_deref().unwrap_or(".")), tag.push, tag.dry_run, tag.force)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_targets_read_as_the_reference_reads_them() {
        assert_eq!(parse("install lint@tools"), Args::Install { plugin: Some("lint".into()), marketplace: Some("tools".into()) });
        assert_eq!(parse("i ./mkt"), Args::Install { plugin: None, marketplace: Some("./mkt".into()) });
        assert_eq!(parse("install @scope"), Args::Install { plugin: Some("@scope".into()), marketplace: None });
        assert_eq!(parse("install a --marketplace=x/y"), Args::InstallFromSource { plugin: "a".into(), source: "x/y".into() });
        assert!(matches!(parse("install a b --marketplace x"), Args::UsageError(_)));
        assert!(matches!(parse("install a@b --marketplace x"), Args::UsageError(message) if message.starts_with("Name the marketplace once")));
    }

    #[test]
    fn marketplace_actions_keep_their_target() {
        assert_eq!(parse("market rm  tools "), Args::Marketplace(Some(Market::Remove("tools".into()))));
        assert_eq!(parse("marketplace add"), Args::Marketplace(Some(Market::Add(String::new()))));
        assert_eq!(parse("marketplace"), Args::Marketplace(None));
        assert_eq!(parse("eval"), Args::Menu);
    }

    #[test]
    fn tag_flags_and_stray_words() {
        let Args::Tag(tag) = parse("tag ./p --push -f extra") else { panic!() };
        assert!(tag.push && tag.force && !tag.dry_run);
        assert_eq!(tag.unknown_flag.as_deref(), Some("extra"));
        assert_eq!(tag.path.as_deref(), Some("./p"));
    }

    #[test]
    fn a_typed_install_that_took_adds_the_reload_and_the_organizations_trust_message() {
        let installed = "Successfully installed plugin: lint@git-abc (scope: user)".to_string();
        assert_eq!(
            typed_install_text(installed.clone(), "Reloaded: 1 plugin".into(), Some("All plugins from our internal marketplace are reviewed.".into())),
            "Successfully installed plugin: lint@git-abc (scope: user)\nReloaded: 1 plugin\nAll plugins from our internal marketplace are reviewed."
        );
        assert_eq!(typed_install_text(installed, String::new(), None), "Successfully installed plugin: lint@git-abc (scope: user)");
    }
}
