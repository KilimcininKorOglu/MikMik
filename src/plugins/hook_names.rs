use std::collections::HashMap;

use parking_lot::Mutex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LeftOut {
    pub source: String,
    pub held_by: String,
}

impl LeftOut {
    pub(crate) fn message(&self) -> String {
        format!("Its hooks.json hooks do not run. \"{}\" holds the same plugin name and comes first", shown(&self.held_by))
    }

    pub(crate) fn guidance(&self) -> String {
        format!(
            "One plugin per name runs hooks.json hooks, so this copy's run only while \"{}\" is disabled. Disable or uninstall the copy you don't need",
            shown(&self.held_by)
        )
    }
}

fn shown(text: &str) -> String {
    crate::plugin_market::display_text(text, 300)
        .chars()
        .map(|c| match c {
            '"' => '\u{201d}',
            '\'' | '\u{2bb}' | '\u{2bc}' => '\u{2019}',
            c => c,
        })
        .collect()
}

fn name_of(source: &str) -> &str {
    source.rsplit_once('@').map_or(source, |(name, _)| name)
}

#[derive(Default)]
pub(crate) struct Names {
    claimed: HashMap<String, String>,
}

impl Names {
    pub(crate) fn claim(&mut self, source: &str) -> Option<String> {
        let name = name_of(source);
        if let Some(holder) = self.claimed.get(name) {
            return Some(holder.clone());
        }
        self.claimed.insert(name.to_string(), source.to_string());
        None
    }
}

static LEFT_OUT: Mutex<Vec<LeftOut>> = Mutex::new(Vec::new());

pub(crate) fn record(left_out: Vec<LeftOut>) {
    let mut held = LEFT_OUT.lock();
    if !left_out.is_empty() || !held.is_empty() {
        *held = left_out;
    }
}

pub(crate) fn left_out() -> Vec<LeftOut> {
    LEFT_OUT.lock().clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_plugin_of_a_name_is_held_by_the_first_and_its_note_names_it() {
        let mut names = Names::default();
        assert_eq!(names.claim("lint@alpha"), None);
        assert_eq!(names.claim("format@alpha"), None);
        assert_eq!(names.claim("lint@beta").as_deref(), Some("lint@alpha"));
        let note = LeftOut { source: "lint@beta".into(), held_by: "lint@alpha".into() };
        assert_eq!(note.message(), "Its hooks.json hooks do not run. \"lint@alpha\" holds the same plugin name and comes first");
        assert_eq!(
            note.guidance(),
            "One plugin per name runs hooks.json hooks, so this copy's run only while \"lint@alpha\" is disabled. Disable or uninstall the copy you don't need"
        );
    }
}
