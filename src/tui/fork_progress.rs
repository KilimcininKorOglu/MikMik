use crate::agent::AgentEvent;

pub(super) const SUBTASK_AGENT_TYPE: &str = "general-purpose";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ForkProgress {
    latest_input: u64,
    latest_output: u64,
    tool_uses: u64,
}

impl ForkProgress {
    pub(super) fn note(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::Usage { usage, .. } => {
                let prompt = usage.input_tokens + usage.cache_creation_input_tokens + usage.cache_read_input_tokens;
                self.latest_input = if prompt > 0 { prompt } else { self.latest_input + self.latest_output };
                self.latest_output = usage.output_tokens;
            }
            AgentEvent::ToolStart { .. } => self.tool_uses += 1,
            _ => {}
        }
    }

    pub(super) fn tokens(&self) -> u64 {
        self.latest_input + self.latest_output
    }

    pub(super) fn tool_uses(&self) -> u64 {
        self.tool_uses
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Usage;

    fn usage(input: u64, cached: u64, output: u64) -> AgentEvent {
        AgentEvent::Usage {
            usage: Usage { input_tokens: input, cache_read_input_tokens: cached, output_tokens: output, ..Usage::default() },
            cost: 0.0,
            total_cost: 0.0,
            context_messages: 0,
        }
    }

    #[test]
    fn the_count_is_the_latest_prompt_and_its_output_and_every_tool_call_counts() {
        let mut progress = ForkProgress::default();
        progress.note(&usage(100, 900, 50));
        assert_eq!(progress.tokens(), 1050);
        progress.note(&AgentEvent::ToolStart { id: "t1".into(), name: "Read".into() });
        progress.note(&AgentEvent::ToolStart { id: "t2".into(), name: "Bash".into() });
        progress.note(&usage(200, 1000, 30));
        assert_eq!(progress.tokens(), 1230, "the latest response replaces the earlier one");
        progress.note(&usage(0, 0, 7));
        assert_eq!(progress.tokens(), 1237, "a response with no prompt count carries the last total forward");
        assert_eq!(progress.tool_uses(), 2);
    }
}
