use std::sync::OnceLock;

use crate::bash_ast::jsre::{re, Re};

pub struct Pattern {
    pattern: Re,
    pub category: &'static str,
    pub warning: &'static str,
}

fn build(table: &[(&str, &str, &'static str, &'static str)]) -> Vec<Pattern> {
    table
        .iter()
        .map(|&(source, flags, category, warning)| Pattern { pattern: re(source, flags), category, warning })
        .collect()
}

fn bash_patterns() -> &'static [Pattern] {
    static PATTERNS: OnceLock<Vec<Pattern>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        build(&[
            (r"\bgit\s+reset\s+--hard\b", "", "git_reset_hard", "Note: may discard uncommitted changes"),
            (r"\bgit\s+push\b[^;&|\n]*[ \t](--force|--force-with-lease|-f)\b", "", "git_force_push", "Note: may overwrite remote history"),
            (
                r"\bgit\s+clean\b(?![^;&|\n]*[ \t](?:-[a-zA-Z]*n|--dry-run))[^;&|\n]*-[a-zA-Z]*f",
                "",
                "git_clean_force",
                "Note: may permanently delete untracked files",
            ),
            (r"\bgit\s+checkout\s+(--\s+)?\.[ \t]*($|[;&|\n])", "", "git_checkout_dot", "Note: may discard all working tree changes"),
            (r"\bgit\s+restore\s+(--\s+)?\.[ \t]*($|[;&|\n])", "", "git_restore_dot", "Note: may discard all working tree changes"),
            (r"\bgit\s+stash[ \t]+(drop|clear)\b", "", "git_stash_drop", "Note: may permanently remove stashed changes"),
            (r"\bgit\s+branch\s+(-D[ \t]|--delete\s+--force|--force\s+--delete)\b", "", "git_branch_force_delete", "Note: may force-delete a branch"),
            (r"\bgit\s+(commit|push|merge)\b[^;&|\n]*--no-verify\b", "", "git_no_verify", "Note: may skip safety hooks"),
            (r"\bgit\s+commit\b[^;&|\n]*--amend\b", "", "git_commit_amend", "Note: may rewrite the last commit"),
            (
                r"(^|[;&|\n][ \t]*)rm\s+-[a-qs-zA-QS-Z]*[rR][a-zA-Z]*f|(^|[;&|\n][ \t]*)rm\s+-[a-eg-zA-Z]*f[a-zA-Z]*[rR]",
                "",
                "rm_recursive_force",
                "Note: may recursively force-remove files",
            ),
            (r"(^|[;&|\n][ \t]*)rm\s+-[a-zA-Z]*[rR]", "", "rm_recursive", "Note: may recursively remove files"),
            (r"(^|[;&|\n][ \t]*)rm\s+-[a-zA-Z]*f", "", "rm_force", "Note: may force-remove files"),
            (r"\b(DROP|TRUNCATE)\s+(TABLE|DATABASE|SCHEMA)\b", "i", "sql_drop_truncate", "Note: may drop or truncate database objects"),
            (r#"\bDELETE\s+FROM\s+\w+[ \t]*(;|"|'|\n|$)"#, "i", "sql_delete_from", "Note: may delete all rows from a database table"),
            (r"\bkubectl\s+delete\b", "", "kubectl_delete", "Note: may delete Kubernetes resources"),
            (r"\bterraform\s+destroy\b", "", "terraform_destroy", "Note: may destroy Terraform infrastructure"),
        ])
    })
}

fn powershell_patterns() -> &'static [Pattern] {
    static PATTERNS: OnceLock<Vec<Pattern>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        build(&[
            (
                r"(?:^|[|;&\n({])[ \t]*(Remove-Item|rm|del|rd|rmdir|ri)\b[^|;&\n}({]*(?:[({](?![ \t]*(?:Remove-Item|rm|del|rd|rmdir|ri)\b)[^|;&\n}({]*)*-Recurse\b[^|;&\n}-]*(?:-(?!Recurse\b)[^|;&\n}-]*)*-Force\b",
                "i",
                "remove_item_recursive_force",
                "Note: may recursively force-remove files",
            ),
            (
                r"(?:^|[|;&\n({])[ \t]*(Remove-Item|rm|del|rd|rmdir|ri)\b[^|;&\n}({]*(?:[({](?![ \t]*(?:Remove-Item|rm|del|rd|rmdir|ri)\b)[^|;&\n}({]*)*-Force\b[^|;&\n}-]*(?:-(?!Force\b)[^|;&\n}-]*)*-Recurse\b",
                "i",
                "remove_item_recursive_force",
                "Note: may recursively force-remove files",
            ),
            (r"(?:^|[|;&\n({])[ \t]*(Remove-Item|rm|del|rd|rmdir|ri)\b[^|;&\n}]*-Recurse\b", "i", "remove_item_recursive", "Note: may recursively remove files"),
            (r"(?:^|[|;&\n({])[ \t]*(Remove-Item|rm|del|rd|rmdir|ri)\b[^|;&\n}]*-Force\b", "i", "remove_item_force", "Note: may force-remove files"),
            (r"\bClear-Content\b[^|;&\n]*\*", "i", "clear_content_glob", "Note: may clear content of multiple files"),
            (r"\bFormat-Volume\b", "i", "format_volume", "Note: may format a disk volume"),
            (r"\bClear-Disk\b", "i", "clear_disk", "Note: may clear a disk"),
            (r"\bgit\s+reset\s+--hard\b", "i", "git_reset_hard", "Note: may discard uncommitted changes"),
            (
                r"\bgit\s+push\b[^|;&\n]*(?:[^\S\n]|\n\s*)(--force|--force-with-lease|-f)\b",
                "i",
                "git_force_push",
                "Note: may overwrite remote history",
            ),
            (
                r"\bgit\s+clean\b(?![^|;&\n]*[ \t](?:-[a-zA-Z]*n|--dry-run))[^|;&\n]*-[a-zA-Z]*f",
                "i",
                "git_clean_force",
                "Note: may permanently delete untracked files",
            ),
            (r"\bgit\s+stash\s+(drop|clear)\b", "i", "git_stash_drop", "Note: may permanently remove stashed changes"),
            (r"\b(DROP|TRUNCATE)\s+(TABLE|DATABASE|SCHEMA)\b", "i", "sql_drop_truncate", "Note: may drop or truncate database objects"),
            (r"\bStop-Computer\b", "i", "stop_computer", "Note: will shut down the computer"),
            (r"\bRestart-Computer\b", "i", "restart_computer", "Note: will restart the computer"),
            (r"\bClear-RecycleBin\b", "i", "clear_recycle_bin", "Note: permanently deletes recycled files"),
        ])
    })
}

fn head(command: &str) -> &str {
    let mut units = 0;
    for (index, ch) in command.char_indices() {
        units += ch.len_utf16();
        if units > 10_000 {
            return &command[..index];
        }
    }
    command
}

fn first<'a>(table: &'a [Pattern], command: &str) -> Result<Option<&'a Pattern>, ()> {
    let command = head(command);
    crate::bash_ast::jsre::checked(|| table.iter().find(|entry| entry.pattern.is_match(command)))
}

const UNCHECKED: &str = "Could not check this command for destructive actions.";

pub fn bash_warning(command: &str) -> Option<&'static str> {
    first(bash_patterns(), command).map_or(Some(UNCHECKED), |entry| entry.map(|p| p.warning))
}

pub fn bash_category(command: &str) -> Option<&'static str> {
    first(bash_patterns(), command).map_or(Some("unchecked"), |entry| entry.map(|p| p.category))
}

pub fn powershell_warning(command: &str) -> Option<&'static str> {
    first(powershell_patterns(), command).map_or(Some(UNCHECKED), |entry| entry.map(|p| p.warning))
}

pub fn powershell_category(command: &str) -> Option<&'static str> {
    first(powershell_patterns(), command).map_or(Some("unchecked"), |entry| entry.map(|p| p.category))
}

pub fn enabled() -> bool {
    matches!(crate::config::growthbook_feature("tengu_destructive_command_warning"), Some(serde_json::Value::Bool(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_failure_warns_without_claiming_a_specific_action() {
        use crate::bash_ast::jsre::fail_next;
        assert_eq!(fail_next(|| bash_warning("git reset --hard")), Some(UNCHECKED));
        assert_eq!(fail_next(|| powershell_warning("Get-ChildItem")), Some(UNCHECKED));
    }

    #[test]
    fn bash_catalog_picks_the_first_matching_entry() {
        let cases = [
            ("git reset --hard HEAD~1", "git_reset_hard", "Note: may discard uncommitted changes"),
            ("git push origin main --force", "git_force_push", "Note: may overwrite remote history"),
            ("git push -f", "git_force_push", "Note: may overwrite remote history"),
            ("git clean -fd", "git_clean_force", "Note: may permanently delete untracked files"),
            ("git checkout .", "git_checkout_dot", "Note: may discard all working tree changes"),
            ("git checkout -- .", "git_checkout_dot", "Note: may discard all working tree changes"),
            ("git restore . && ls", "git_restore_dot", "Note: may discard all working tree changes"),
            ("git stash drop", "git_stash_drop", "Note: may permanently remove stashed changes"),
            ("git branch -D topic", "git_branch_force_delete", "Note: may force-delete a branch"),
            ("git commit -m x --no-verify", "git_no_verify", "Note: may skip safety hooks"),
            ("git commit --amend", "git_commit_amend", "Note: may rewrite the last commit"),
            ("rm -rf build", "rm_recursive_force", "Note: may recursively force-remove files"),
            ("ls; rm -fr build", "rm_recursive_force", "Note: may recursively force-remove files"),
            ("rm -r build", "rm_recursive", "Note: may recursively remove files"),
            ("rm -f build", "rm_force", "Note: may force-remove files"),
            ("psql -c 'drop table users'", "sql_drop_truncate", "Note: may drop or truncate database objects"),
            ("echo 'DELETE FROM users;'", "sql_delete_from", "Note: may delete all rows from a database table"),
            ("kubectl delete pod x", "kubectl_delete", "Note: may delete Kubernetes resources"),
            ("terraform destroy -auto-approve", "terraform_destroy", "Note: may destroy Terraform infrastructure"),
        ];
        for (command, category, warning) in cases {
            assert_eq!(bash_category(command), Some(category), "{command}");
            assert_eq!(bash_warning(command), Some(warning), "{command}");
        }
    }

    #[test]
    fn bash_catalog_leaves_safe_forms_alone() {
        for command in [
            "git clean -nfd",
            "git clean -fd --dry-run",
            "git checkout .gitignore",
            "git checkout main",
            "git push origin main",
            "echo rm -rf build",
            "git stash",
            "DELETE FROM users WHERE id = 1",
            "ls",
        ] {
            assert_eq!(bash_warning(command), None, "{command}");
        }
    }

    #[test]
    fn only_the_first_ten_thousand_units_are_read() {
        let beyond = format!("{}rm -rf x", ";".repeat(10_000));
        assert_eq!(bash_warning(&beyond), None);
        let inside = format!("{}rm -rf x", ";".repeat(9_990));
        assert_eq!(bash_category(&inside), Some("rm_recursive_force"));
    }

    #[test]
    fn powershell_catalog_matches_cmdlets_and_aliases() {
        let cases = [
            ("Remove-Item -Recurse -Force C:\\x", "remove_item_recursive_force"),
            ("rm x -Force -Recurse", "remove_item_recursive_force"),
            ("del -Recurse x", "remove_item_recursive"),
            ("ri -Force x", "remove_item_force"),
            ("Clear-Content *.log", "clear_content_glob"),
            ("Format-Volume -DriveLetter D", "format_volume"),
            ("Clear-Disk -Number 1", "clear_disk"),
            ("git reset --hard", "git_reset_hard"),
            ("git push origin x -f", "git_force_push"),
            ("git clean -fdx", "git_clean_force"),
            ("git stash clear", "git_stash_drop"),
            ("DROP DATABASE x", "sql_drop_truncate"),
            ("Stop-Computer", "stop_computer"),
            ("Restart-Computer -Force", "restart_computer"),
            ("Clear-RecycleBin -Force", "clear_recycle_bin"),
        ];
        for (command, category) in cases {
            assert_eq!(powershell_category(command), Some(category), "{command}");
        }
        assert_eq!(powershell_warning("Stop-Computer"), Some("Note: will shut down the computer"));
        assert_eq!(powershell_warning("Restart-Computer"), Some("Note: will restart the computer"));
        assert_eq!(powershell_warning("Clear-RecycleBin"), Some("Note: permanently deletes recycled files"));
        assert_eq!(powershell_warning("Get-ChildItem"), None);
    }
}
