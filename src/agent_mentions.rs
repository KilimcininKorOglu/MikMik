use std::sync::LazyLock;

use serde_json::{json, Value};

use crate::agents::AgentDef;

pub mod skills;

pub fn mentions(text: &str) -> Vec<String> {
    static QUOTED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?:^|[\s\x{3002}\x{3001}\x{FF1F}\x{FF01}])@"([A-Za-z0-9_:.@-]+) \(agent\)""#).unwrap()
    });
    static PLAIN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[\s\x{3002}\x{3001}\x{FF1F}\x{FF01}])@(agent-[A-Za-z0-9_:.@-]*[A-Za-z0-9_])").unwrap()
    });
    if !text.contains('@') {
        return Vec::new();
    }
    let masked = crate::file_mentions::without_markup(text);
    let mut seen = std::collections::HashSet::new();
    QUOTED.captures_iter(&masked)
        .chain(PLAIN.captures_iter(&masked))
        .map(|capture| capture.get(1).unwrap().as_str())
        .filter(|name| seen.insert(*name))
        .map(str::to_owned)
        .collect()
}

pub struct AgentMention {
    pub agent_type: String,
}

impl AgentMention {
    pub fn record(&self) -> Value {
        json!({"type": "agent_mention", "agentType": self.agent_type})
    }

    pub fn block(&self) -> String {
        format!(
            "<system-reminder>\nThe user has expressed a desire to invoke the agent \"{}\". Please invoke the agent appropriately, passing in the required context to it. \n</system-reminder>",
            self.agent_type
        )
    }
}

pub fn attach(text: &str, agents: &[AgentDef]) -> Vec<AgentMention> {
    let names = mentions(text);
    if names.is_empty() {
        return Vec::new();
    }
    let active: std::collections::HashSet<_> = agents.iter().map(|agent| agent.agent_type.as_str()).collect();
    names.into_iter().filter_map(|name| {
        if let Some(bare) = name.strip_prefix("agent-").filter(|bare| active.contains(bare)) {
            return Some(AgentMention { agent_type: bare.to_owned() });
        }
        active.contains(name.as_str()).then_some(AgentMention { agent_type: name })
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(agent_type: &str) -> AgentDef {
        AgentDef { agent_type: agent_type.into(), ..AgentDef::builtin() }
    }

    #[test]
    fn mentions_take_the_quoted_form_then_the_prefixed_one_each_once() {
        assert_eq!(
            mentions(r#"ask @"code-reviewer (agent)" and @agent-Explore, then @agent-Explore again"#),
            vec!["code-reviewer", "agent-Explore"]
        );
        assert_eq!(mentions("mail@agent-x"), Vec::<String>::new());
        assert_eq!(mentions("@agent-code.review... @agent-code.review: @agent-Explore-"), vec!["agent-code.review", "agent-Explore"]);
        assert!(mentions("@agent-...").is_empty());
        assert_eq!(mentions("\u{3002}@agent-plan"), vec!["agent-plan"]);
        assert_eq!(mentions(r#"@"two words (agent)""#), Vec::<String>::new());
    }

    #[test]
    fn a_mention_names_an_active_agent_without_or_with_its_prefix() {
        let agents = [agent("Explore"), agent("agent-smith")];
        let types = |text: &str| attach(text, &agents).into_iter().map(|found| found.agent_type).collect::<Vec<_>>();
        assert_eq!(types("@agent-Explore @agent-missing @agent-agent-smith @agent-smith"), vec!["Explore", "agent-smith", "agent-smith"]);
        assert_eq!(types(r#"@"Explore (agent)""#), vec!["Explore"]);
        let found = &attach("@agent-Explore", &agents)[0];
        assert_eq!(found.record(), json!({"type": "agent_mention", "agentType": "Explore"}));
        assert_eq!(
            found.block(),
            "<system-reminder>\nThe user has expressed a desire to invoke the agent \"Explore\". Please invoke the agent appropriately, passing in the required context to it. \n</system-reminder>"
        );
    }

    #[test]
    fn mentions_inside_app_references_and_bracket_runs_are_not_read() {
        let cases = [
            ("see @[notes](claude-ref:doc_1 \"Notes\") and @src/a.rs", "see @                                ) and @src/a.rs"),
            ("@[x] @y.rs", "@  ] @y.rs"),
            (
                "@[a/b.rs] @[label](https://docs.google.com/document/d/abcdefghijklmnop12) @z",
                "@                                                                       ) @z",
            ),
            ("look @[foo @agent-Explore] then @agent-plan", "look @                   ] then @agent-plan"),
            ("@[x]/a.rs @c", "@[x]/a.rs @c"),
            ("@[open @agent-x\n@agent-y", "@[open @agent-x\n@agent-y"),
            ("@[t](claude-ref:a \"T\") @\"q @w\" @k", "@                    ) @\"q @w\" @k"),
            ("a @[x \\] y] @b", "a @       ] @b"),
            ("@[a [b] c] @d", "@        ] @d"),
            ("@[l](u) @e", "@         "),
            ("x @\"@[k] y\" @f", "x @\"@  ] y\" @f"),
            ("@[a](claude-ref:z \"t\")@[b] @g", "@                    )@  ] @g"),
            ("(@[p](q)) @h", "(@          "),
            (
                "日本語 @[ラベル](claude-ref:id \"タイトル\") @i 😀",
                "日本語 @                          ) @i 😀",
            ),
            ("plain @a.rs", "plain @a.rs"),
        ];
        for (prompt, masked) in cases {
            assert_eq!(crate::file_mentions::without_markup(prompt), masked, "{prompt:?}");
        }
        assert_eq!(mentions("look @[foo @agent-Explore] then @agent-plan"), vec!["agent-plan"]);
        assert_eq!(crate::file_mentions::extract("see @[notes](claude-ref:doc_1 \"Notes\") and @src/a.rs"), vec!["src/a.rs"]);
    }
}
