use std::collections::HashMap;
use std::sync::OnceLock;

const SKILL: &str = "A skill active in this turn";
const MATCH: &str = "The match is on the command text, with quotes resolved on Bash (case-insensitive in PowerShell, so a lowercase short flag can trip an uppercase one), so message, body or path text that merely contains one of these fragments trips it too; reword that text if so.";
const ASKED: &str = "If the user explicitly asked for the refused form, say it cannot run inside this skill instead of substituting something else or routing it through another tool.";

pub const COMMIT: [&str; 13] = [
    "git commit *--fil*", "git commit -F*", "git commit * -F*", "git commit *--te*", "git commit -t*", "git commit * -t*",
    "git commit *--pathspec-fr*", "git commit *--no-veri*", "git commit *--no-g*", "git commit *--am*",
    "git commit *--allow-empty*", "git commit *--reu*", "git commit *--ree*",
];
pub const PUSH: [&str; 20] = [
    "git push *--force*", "git push -f*", "git push * -f*", "git push *--de*", "git push -d*", "git push * -d*",
    "git push * :**", "git push *\":**", "git push *':**", "git push * +*", "git push *\"+*", "git push *'+*",
    "git push *--pu*", "git push -o*", "git push * -o*", "git push *--m*", "git push *--pru*", "git push *--no-veri*",
    "git push *--rece*", "git push *--e*",
];
pub const PR_CREATE: [&str; 10] = [
    "gh pr create *--repo*", "gh pr create -R*", "gh pr create * -R*", "gh pr create *--body-file*", "gh pr create -F*",
    "gh pr create * -F*", "gh pr create *--head*", "gh pr create -H*", "gh pr create * -H*", "gh pr create *--recover*",
];
pub const PR_CREATE_BASE: [&str; 2] = ["gh pr create *--base*", "gh pr create * -B*"];
pub const OUTPUT: [&str; 1] = ["git *--output*"];
pub const CHECKOUT: [&str; 3] = ["git checkout *--f*", "git checkout -f*", "git checkout * -f*"];
pub const ADD: [&str; 6] = ["git add --f*", "git add * --f*", "git add -f*", "git add * -f*", "git add --c*", "git add * --c*"];
pub const PR_EDIT: [&str; 10] = [
    "gh pr edit *--repo*", "gh pr edit -R*", "gh pr edit * -R*", "gh pr edit *--body-file*", "gh pr edit -F*", "gh pr edit * -F*",
    "gh pr edit *--base*", "gh pr edit -B*", "gh pr edit * -B*", "gh pr edit http*",
];

const BASH_ONLY: [&str; 3] = ["gh pr create -R*", "gh pr create -F*", "gh pr create -H*"];

pub fn rules(patterns: &[&str]) -> Vec<String> {
    patterns
        .iter()
        .flat_map(|pattern| {
            if BASH_ONLY.contains(pattern) {
                vec![format!("Bash({pattern})")]
            } else {
                vec![format!("Bash({pattern})"), format!("PowerShell({pattern})")]
            }
        })
        .collect()
}

fn commit() -> String {
    format!("{SKILL} refuses `git commit` options that read the message from a file or template, skip hooks, amend, reuse a message or allow an empty commit (tokens starting `--fil`, `--te`, `--pathspec-fr`, `--no-veri`, `--no-g`, `--am`, `--allow-empty`, `--reu`, `--ree`, ` -F`, ` -t`). The option is refused, not the commit: pass the message inline with `-m` as the skill's example shows. {MATCH} {ASKED}")
}

fn push() -> String {
    format!("{SKILL} refuses `git push` forms that force, delete, mirror or prune refs, set push options, skip the pre-push hook or name a receive-pack (tokens starting `--force`, ` -f`, ` +`, `--de`, ` -d`, ` :`, `--m`, `--pru`, `--pu`, ` -o`, `--no-veri`, `--rece`, `--e`). A plain push of the branch to the configured remote is fine. The match is on the command text, so a ref name containing one of these fragments trips it too; tell the user rather than rewriting the command to slip past. {ASKED}")
}

fn pr_create() -> String {
    format!("{SKILL} runs `gh pr create` only in its instructed form and refuses `--repo`/`-R`, `--head`/`-H`, `--body-file`/`-F` and `--recover` on it. The option is refused, not opening the pull request: re-run it with the title and body passed inline as the skill's example shows; that retry is the intended fix, not a workaround. {MATCH} {ASKED}")
}

fn pr_create_base() -> String {
    format!("{SKILL} refuses `--base`/`-B` on `gh pr create` in PowerShell, where the `-b` short form of `--body` trips it too: spell it `--body`. The option is refused, not opening the pull request: if the default branch is the intended target, re-run it without `--base`, with the title and body passed inline as the skill's example shows, and the pull request opens against it. {MATCH} {ASKED}")
}

fn pr_edit() -> String {
    format!("{SKILL} refuses `gh pr edit` with `--repo`/`-R`, `--body-file`/`-F`, `--base`/`-B` or a URL selector: edit the current branch's PR with the title and body passed inline and no selector. {MATCH} {ASKED}")
}

fn output() -> String {
    format!("{SKILL} refuses `--output` on git commands (it writes to an arbitrary path): drop it and read stdout. {MATCH}")
}

fn checkout() -> String {
    format!("{SKILL} refuses `git checkout` with `--force`/`-f` (tokens starting `--f` or ` -f`): create the branch with a plain `git checkout -b`. The match is on the command text, so a branch name containing `--f` trips it too. {ASKED}")
}

fn add() -> String {
    format!("{SKILL} refuses `git add` with `--force`/`-f` (it stages ignored files such as `.env`) or `--chmod` (tokens starting `--f`, `-f`, `--c`): stage the paths by name without the option. {MATCH} {ASKED}")
}

fn table() -> &'static HashMap<String, String> {
    static TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut map = HashMap::new();
        let mut put = |rules: Vec<String>, text: String| {
            for rule in rules {
                map.insert(rule, text.clone());
            }
        };
        put(rules(&COMMIT), commit());
        put(rules(&PUSH), push());
        put(rules(&PR_CREATE), pr_create());
        put(PR_CREATE_BASE.iter().map(|pattern| format!("PowerShell({pattern})")).collect(), pr_create_base());
        put(rules(&PR_EDIT), pr_edit());
        put(rules(&OUTPUT), output());
        put(rules(&CHECKOUT), checkout());
        put(rules(&ADD), add());
        map
    })
}

pub fn explanation(source: &str, rule: &str) -> Option<&'static str> {
    (source == "command").then(|| table().get(rule).map(String::as_str)).flatten()
}

pub fn explain(message: String, source: &str, rule: &str) -> String {
    match explanation(source, rule) {
        Some(text) if !message.ends_with(&format!(" {text}")) => format!("{message} {text}"),
        _ => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_command_sourced_rules_in_the_table_carry_an_explanation() {
        let rule = "Bash(git commit -F*)";
        assert!(explanation("command", rule).unwrap().starts_with("A skill active in this turn refuses `git commit` options"));
        assert_eq!(explanation("session", rule), None);
        assert_eq!(explanation("command", "Bash(git commit -m*)"), None);
        assert_eq!(explanation("command", "Bash(git status)"), None);
    }

    #[test]
    fn pr_rules_that_name_a_short_flag_exist_for_bash_alone() {
        assert!(explanation("command", "Bash(gh pr create -R*)").is_some());
        assert!(explanation("command", "PowerShell(gh pr create -R*)").is_none());
        assert!(explanation("command", "PowerShell(gh pr create *--repo*)").is_some());
        assert!(explanation("command", "Bash(gh pr create *--base*)").is_none());
        assert!(explanation("command", "PowerShell(gh pr create * -B*)").unwrap().contains("`--base`/`-B` on `gh pr create` in PowerShell"));
    }

    #[test]
    fn every_listed_pattern_has_its_own_family_text() {
        let table = table();
        let families = [
            (rules(&COMMIT), "refuses `git commit` options"),
            (rules(&PUSH), "refuses `git push` forms"),
            (rules(&PR_CREATE), "runs `gh pr create` only in its instructed form"),
            (rules(&PR_EDIT), "refuses `gh pr edit` with"),
            (rules(&OUTPUT), "refuses `--output` on git commands"),
            (rules(&CHECKOUT), "refuses `git checkout` with"),
            (rules(&ADD), "refuses `git add` with"),
        ];
        let mut total = 0;
        for (rules, lead) in families {
            for rule in rules {
                assert!(table[&rule].contains(lead), "{rule}");
                total += 1;
            }
        }
        assert_eq!(total, 2 * 63 - 3);
        assert_eq!(table.len(), total + PR_CREATE_BASE.len());
    }

    #[test]
    fn the_explanation_follows_the_message_once() {
        let message = "Permission to use Bash with command git push -f has been denied.".to_string();
        let once = explain(message.clone(), "command", "Bash(git push -f*)");
        assert!(once.starts_with(&format!("{message} A skill active in this turn refuses `git push` forms")));
        assert_eq!(explain(once.clone(), "command", "Bash(git push -f*)"), once);
        assert_eq!(explain(message.clone(), "cliArg", "Bash(git push -f*)"), message);
    }
}
