use super::Policy;
use crate::bash_ast::jsre::re;

pub(crate) const CHANGES_SET_ASIDE: &str = "git stopped at a path that the sandbox keeps read-only, and may already have taken uncommitted changes out of the working tree. Unless the command was meant to discard them, they are probably in a stash, an autostash or an unreferenced commit. Stop here: change and delete nothing under .git whatever git suggests, commit nothing, and do not run the command again, inside or outside the sandbox. Tell the user and show them git's message.";

pub(crate) const HALF_DONE: &str = "Whatever the exit code, git may have failed to change some files: the sandbox keeps paths such as settings and skills in .claude read-only. Those files are still as before, so do not commit them, and do not push a commit that this command made. They can run code, so do not redo the command outside the sandbox on your own: tell the user.";

pub(crate) const HOOK_NOT_WRITTEN: &str = "git could not write a hook file, so the clone or init did not finish. This is likely the sandbox, which keeps git\u{2019}s hooks and config read-only on purpose.";

pub(crate) const CONFIG_NOT_WRITTEN: &str = "git could not write its config file. This is likely the sandbox, which keeps git\u{2019}s config and hooks read-only on purpose. What git meant to save there (a remote, an upstream branch, a setting) was not saved.";

pub(crate) const SSH_AGENT_OUT_OF_REACH: &str = "On Linux this sandbox does not let commands open Unix sockets, so ssh cannot reach the ssh-agent and has no key from it to offer. That is a likely cause of the error above.";

const REFUSED_WRITE: &str = r"^(error|warning|fatal): (unable to (unlink|create|rmdir)|failed to open file|cannot create directory at) [^\n]*: (Read-only file system|(Device or r|R)esource busy|Operation not permitted|Permission denied)$";

const GAVE_UP: &str = r"^fatal: (could not (reset (--hard|index file)|move back to)|read-tree failed)";

const LONGEST_LINE: usize = 65536;

pub(crate) fn notes(policy: &Policy, output: &str, code: Option<i32>) -> Vec<&'static str> {
    let strict = policy.filesystem_strict();
    let mut notes = Vec::new();
    if strict {
        notes.extend(checkout_note(output, code));
    }
    let unsandboxed_allowed = policy.allow_unsandboxed && !super::eval_confined() && !crate::code_mode::startup::desktop_host();
    if code != Some(0) && !unsandboxed_allowed {
        notes.extend(refusal_note(output, strict, ssh_agent_blocked(policy)));
    }
    notes
}

pub(crate) fn checkout_note(output: &str, code: Option<i32>) -> Option<&'static str> {
    if !re(REFUSED_WRITE, "m").is_match(output) {
        return None;
    }
    let count = |prefix: &str| output.split('\n').filter(|line| line.starts_with(prefix)).count();
    if re(GAVE_UP, "im").is_match(output)
        || count("Created autostash") > count("Applied autostash")
        || re("^Saved working directory", "m").is_match(output) && re("^error: unable to write file ", "m").is_match(output)
    {
        return Some(CHANGES_SET_ASIDE);
    }
    if code != Some(0) && !re("^(Switched to|HEAD is now at) ", "m").is_match(output) {
        return None;
    }
    Some(HALF_DONE)
}

pub(crate) fn refusal_note(output: &str, strict: bool, ssh_agent_blocked: bool) -> Option<&'static str> {
    let lines: Vec<&str> = output
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| line.len() <= LONGEST_LINE || line.encode_utf16().count() <= LONGEST_LINE)
        .collect();
    let files = strict && !cfg!(windows);
    if files && lines.iter().any(|line| hook_not_copied(line)) {
        return Some(HOOK_NOT_WRITTEN);
    }
    if files && lines.iter().any(|line| config_not_written(line)) {
        return Some(CONFIG_NOT_WRITTEN);
    }
    if ssh_agent_blocked && lines.iter().any(|line| spans(line, "", &[": Permission denied (publickey"], &[")."])) {
        return Some(SSH_AGENT_OUT_OF_REACH);
    }
    None
}

fn hook_not_copied(line: &str) -> bool {
    spans(line, "fatal: cannot copy '", &["' to '", "/.git/hooks/"], &["': Operation not permitted"])
}

fn config_not_written(line: &str) -> bool {
    const ENDS: [&str; 4] = [": Read-only file system", ": Device or resource busy", ": File exists", ": Operation not permitted"];
    spans(line, "error: could not write config file ", &[], &ENDS) || spans(line, "error: could not lock config file ", &[], &ENDS)
}

fn spans(line: &str, head: &str, middles: &[&str], ends: &[&str]) -> bool {
    let Some(end) = ends.iter().find(|end| line.ends_with(*end)) else {
        return false;
    };
    if !line.starts_with(head) {
        return false;
    }
    let mut at = head.len();
    for middle in middles {
        let Some(found) = line[at..].find(middle) else {
            return false;
        };
        at += found + middle.len();
    }
    at <= line.len() - end.len()
}

fn ssh_agent_blocked(policy: &Policy) -> bool {
    cfg!(target_os = "linux")
        && crate::runtime_env::var_os("SSH_AUTH_SOCK").is_some_and(|sock| !sock.is_empty())
        && !policy.allow_all_unix_sockets
        && policy.active()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkout_that_could_not_replace_a_protected_file_is_half_done() {
        let output = "error: unable to unlink old '.claude/settings.json': Read-only file system\nSwitched to branch 'feature'\n";
        assert_eq!(checkout_note(output, Some(0)), Some(HALF_DONE));
        let failed = "error: unable to unlink old '.claude/settings.json': Read-only file system\n";
        assert_eq!(checkout_note(failed, Some(1)), None);
        let reset = "error: unable to create file .claude/skills/x/SKILL.md: Operation not permitted\nHEAD is now at abc1234 msg\n";
        assert_eq!(checkout_note(reset, Some(128)), Some(HALF_DONE));
        assert_eq!(checkout_note("error: unable to unlink old 'a': No such file or directory\nSwitched to branch 'x'\n", Some(0)), None);
    }

    #[test]
    fn a_stash_or_autostash_left_behind_is_set_aside() {
        let autostash = "Created autostash: 1a2b3c\nerror: unable to unlink old '.claude/settings.json': Read-only file system\n";
        assert_eq!(checkout_note(autostash, Some(1)), Some(CHANGES_SET_ASIDE));
        let applied = "Created autostash: 1a2b3c\nwarning: unable to unlink '.claude/a': Device or resource busy\nApplied autostash.\nSwitched to branch 'x'\n";
        assert_eq!(checkout_note(applied, Some(0)), Some(HALF_DONE));
        let stash = "Saved working directory and index state WIP on main: abc\nerror: unable to write file .claude/settings.json\nerror: unable to create file .claude/settings.json: Permission denied\n";
        assert_eq!(checkout_note(stash, Some(1)), Some(CHANGES_SET_ASIDE));
        let gave_up = "error: unable to unlink old '.claude/x': Resource busy\nFATAL: Could not reset index file to revision 'HEAD'.\n";
        assert_eq!(checkout_note(gave_up, Some(128)), Some(CHANGES_SET_ASIDE));
    }

    #[test]
    fn a_hook_or_config_git_could_not_write_is_named() {
        let named = |note: &'static str| (!cfg!(windows)).then_some(note);
        let hook = "fatal: cannot copy '/usr/share/git-core/templates/hooks/pre-commit.sample' to '/w/repo/.git/hooks/pre-commit.sample': Operation not permitted";
        assert_eq!(refusal_note(hook, true, false), named(HOOK_NOT_WRITTEN));
        assert_eq!(refusal_note(hook, false, false), None);
        let config = "error: could not lock config file .git/config: File exists\r\n";
        assert_eq!(refusal_note(config, true, false), named(CONFIG_NOT_WRITTEN));
        assert_eq!(refusal_note("error: could not write config file .git/config: No space left", true, false), None);
    }

    #[test]
    fn a_refused_ssh_key_names_the_agent_only_where_it_is_out_of_reach() {
        let ssh = "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.";
        assert_eq!(refusal_note(ssh, true, true), Some(SSH_AGENT_OUT_OF_REACH));
        assert_eq!(refusal_note(ssh, true, false), None);
    }

    #[test]
    fn spans_needs_its_middles_before_the_end() {
        assert!(spans("a x b y c", "a", &[" x ", " y "], &["c"]));
        assert!(!spans("a y b x c", "a", &[" x ", " y "], &["c"]));
        assert!(!spans("ab", "a", &["b"], &["b"]));
    }
}
