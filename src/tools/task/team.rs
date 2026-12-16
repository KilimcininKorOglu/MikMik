use super::*;

pub(crate) struct Spec {
    pub name: String,
    pub task_id: String,
    pub description: String,
    pub prompt: String,
    pub subagent_type: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Phase {
    Running,
    Idle,
    Gone,
}

pub(crate) fn phase(rt: &Runtime, task_id: &str) -> Phase {
    let sessions = rt.agent_sessions.lock().unwrap_or_else(|error| error.into_inner());
    match sessions.get(task_id).map(|session| &session.state) {
        Some(AgentState::Idle { .. }) => Phase::Idle,
        Some(AgentState::Running | AgentState::Resuming | AgentState::Stopping) => Phase::Running,
        Some(AgentState::StoppedByUser) | None => Phase::Gone,
    }
}

pub(crate) fn teammate_model(rt: &Runtime, custom_agent: Option<&crate::agents::AgentDef>, model: Option<&str>) -> String {
    let leader = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
    teammate_model_for(custom_agent, model, leader)
}

fn teammate_model_for(custom_agent: Option<&crate::agents::AgentDef>, model: Option<&str>, leader: String) -> String {
    agent_model_override(model, custom_agent).unwrap_or(leader)
}

pub(crate) fn teammate_definition(rt: &Runtime, subagent_type: &str) -> Option<crate::agents::AgentDef> {
    crate::agents::discover(&rt.cwd()).into_iter().find(|agent| {
        agent.agent_type == subagent_type
            && (agent.source != crate::agents::AgentSource::BuiltIn || crate::builtin_agents::runs_as_defined(agent))
    })
}

pub(crate) fn launch(rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>, tool_use_id: &str, spec: Spec) -> Result<(PathBuf, Arc<tokio::sync::Notify>), String> {
    let scope = rt.api.request_scope().map_err(|error| format!("Could not obtain conversation ID: {error}"))?;
    let session_id = scope.session_id().to_string();
    let subagent_type = crate::agents::resolve_launch_type(spec.subagent_type.as_deref(), &rt.cwd())?;
    let custom_agent = teammate_definition(rt, &subagent_type);
    let override_model = agent_model_override(spec.model.as_deref(), custom_agent.as_ref());
    let resolved_model = teammate_model(rt, custom_agent.as_ref(), spec.model.as_deref());
    let task_id = spec.task_id.clone();
    let provenance = make_agent_definition(&subagent_type, custom_agent.as_ref())
        .map_err(|error| format!("Could not capture agent definition: {error}"))?;
    if rt.session_persistence {
        write_agent_definition(rt, &session_id, &task_id, &provenance)
            .map_err(|error| format!("Could not persist agent definition: {error}"))?;
    }
    let run_id = super::super::monitor::run_id();
    let output_path = prepare_output(rt, &session_id, &task_id)
        .map_err(|error| format!("Could not create the agent output file: {error}"))?;
    let started = Instant::now();
    let live_transcript = register_launch(rt, AgentMeta {
        session_id: session_id.clone(),
        task_id: task_id.clone(),
        description: spec.description.clone(),
        subagent_type: subagent_type.clone(),
        launch_tool_use_id: tool_use_id.to_string(),
        prompt: spec.prompt.clone(),
        output_path: output_path.clone(),
        model: resolved_model.clone(),
        started,
        usage_history_start: 0,
        live_transcript: false,
        parent_task_id: rt.agent_task_id().map(str::to_string),
    });
    let bg = Background {
        session_id,
        task_id: task_id.clone(),
        run_id: run_id.clone(),
        tool_use_id: tool_use_id.to_string(),
        description: spec.description.clone(),
        subagent_type: subagent_type.clone(),
        output_path: output_path.clone(),
        prompt: spec.prompt.clone(),
        model: resolved_model,
        started,
        usage_history_start: 0,
        resumed: false,
        names_tool_use: false,
        live_transcript,
        output_file_readable: false,
        named_model: None,
        skill_limit: None,
    };
    let gate = Arc::new(tokio::sync::Notify::new());
    let review_required = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode == crate::permissions::Mode::Auto;
    let context = TaskContext {
        scope,
        task_id: task_id.clone(),
        run_id,
        description: spec.description.clone(),
        subagent_type: subagent_type.clone(),
        started,
        parent_epoch: rt.parent_requests.current(),
        forked: false,
        effort: None,
    };
    let (agent_rt, description, prompt, parent, agent_gate, parent_journal) = (
        rt.clone(),
        spec.description,
        spec.prompt,
        tool_use_id.to_string(),
        gate.clone(),
        rt.journal_fork(),
    );
    spawn_background(rt.clone(), tx.clone(), bg, review_required, Some(gate.clone()), move |agent_tx| {
        crate::agent::run_subagent_with_provenance(
            agent_rt, description, prompt, subagent_type, override_model, parent, agent_tx, Some(agent_gate),
            parent_journal, context, None, None, false, custom_agent, None, Some(provenance), Vec::new(),
        )
    });
    Ok((output_path, gate))
}

pub(crate) fn resume(rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>, task_id: &str, text: String) -> bool {
    let mut sessions = rt.agent_sessions.lock().unwrap_or_else(|error| error.into_inner());
    let Some(session) = sessions.get_mut(task_id) else { return false };
    let scope = match &session.state {
        AgentState::Idle { continuation, .. } => match continuation_scope(continuation, &session.meta.session_id) {
            Ok(scope) => scope,
            Err(_) => return false,
        },
        _ => return false,
    };
    let AgentState::Idle { continuation, messages } = std::mem::replace(&mut session.state, AgentState::Resuming) else {
        return false;
    };
    if !continuation.rt.journal_is_current() {
        sessions.remove(task_id);
        return false;
    }
    let meta = session.meta.clone();
    session.cancellation = Arc::new(AgentCancellation::default());
    session.state = AgentState::Running;
    drop(sessions);
    let started = Instant::now();
    let run_id = super::super::monitor::run_id();
    let review_required = continuation.mode == "auto"
        || rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode == crate::permissions::Mode::Auto;
    let context = TaskContext {
        scope,
        task_id: meta.task_id.clone(),
        run_id: run_id.clone(),
        description: meta.description.clone(),
        subagent_type: meta.subagent_type.clone(),
        started,
        parent_epoch: rt.parent_requests.current(),
        forked: false,
        effort: None,
    };
    let bg = Background {
        session_id: meta.session_id,
        task_id: meta.task_id,
        run_id,
        tool_use_id: meta.launch_tool_use_id,
        description: meta.description,
        subagent_type: meta.subagent_type,
        output_path: meta.output_path,
        prompt: meta.prompt,
        model: meta.model,
        started,
        usage_history_start: meta.usage_history_start,
        resumed: true,
        names_tool_use: false,
        live_transcript: meta.live_transcript,
        output_file_readable: false,
        named_model: None,
        skill_limit: None,
    };
    let agent_rt = rt.clone();
    spawn_background(rt.clone(), tx.clone(), bg, review_required, None, move |agent_tx| async move {
        crate::agent::resume_teammate(agent_rt, continuation, messages, &text, context, agent_tx).await
    });
    true
}

pub(crate) fn conversation(rt: &Runtime, task_id: &str) -> Option<(Vec<crate::api::Message>, String)> {
    let sessions = rt.agent_sessions.lock().unwrap_or_else(|error| error.into_inner());
    let session = sessions.get(task_id)?;
    let prompt = session.meta.prompt.clone();
    if let AgentState::Idle { messages, .. } = &session.state {
        return Some((messages.clone(), prompt));
    }
    drop(sessions);
    let messages = mirrored_agent(task_id).map(|(_, messages)| messages).unwrap_or_default();
    Some((messages, prompt))
}

pub(crate) fn tell(rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>, task_id: &str, text: String) -> bool {
    if phase(rt, task_id) == Phase::Idle {
        return resume(rt, tx, task_id, text);
    }
    match agent_channels(rt, task_id) {
        Some((inbox, _)) => {
            inbox.lock().unwrap_or_else(|error| error.into_inner()).push(text);
            true
        }
        None => false,
    }
}

pub(crate) fn end(rt: &Runtime, task_id: &str) {
    let _ = halt(rt, task_id);
}

pub(super) fn finish(
    rt: Arc<Runtime>,
    tx: UnboundedSender<AgentEvent>,
    bg: Background,
    result: anyhow::Result<RunResult>,
    stopped_by: Option<StopBy>,
) {
    let stopped = stopped_by.is_some();
    let mut result = if stopped { Err(anyhow::anyhow!("Agent stopped")) } else { crate::agent::guard_result_delivery(&rt, result) };
    let continuation = result.as_mut().ok().and_then(|run| run.continuation.take());
    // Messages sent to the agent by its id while it ran wait in its session inbox; they join
    // whatever the mailbox holds for the next turn.
    let carried: Vec<String> = agent_channels(&rt, &bg.task_id)
        .map(|(inbox, _)| std::mem::take(&mut *inbox.lock().unwrap_or_else(|error| error.into_inner())))
        .unwrap_or_default();
    let ended = crate::teams::runtime::Ended {
        carried,
        task_id: bg.task_id.clone(),
        text: result.as_ref().ok().map(|run| run.text.clone()),
        messages: result.as_ref().ok().map(|run| run.messages.clone()).unwrap_or_default(),
        failure: match (&result, stopped_by) {
            (Err(error), None) => Some(failure_text(error, &bg.model)),
            _ => None,
        },
        interrupted: matches!(stopped_by, Some(StopBy::User | StopBy::Swept | StopBy::Parent)),
        shut_down: stopped_by == Some(StopBy::System),
    };
    write_transcript(&rt, &bg, &result);
    if !bg.resumed {
        write_meta(&rt, &bg, "background", false);
    }
    let messages = result.map(|run| run.messages).unwrap_or_default();
    mark_ended(&bg.task_id);
    let _ = settle_session(&rt, &bg.task_id, continuation, messages, stopped_by);
    crate::teams::runtime::turn_ended(&rt, &tx, ended);
}

#[cfg(test)]
mod teammate_model_tests {
    use super::teammate_model_for;

    #[test]
    fn a_teammate_runs_on_the_leaders_model_unless_one_is_named() {
        let leader = || "claude-opus-4-8".to_string();
        assert_eq!(teammate_model_for(None, None, leader()), "claude-opus-4-8");
        assert_eq!(teammate_model_for(None, Some("inherit"), leader()), "claude-opus-4-8");
        assert_eq!(teammate_model_for(None, Some("claude-sonnet-5"), leader()), "claude-sonnet-5");
        let defined = crate::agents::AgentDef { model: Some("claude-sonnet-5".into()), ..crate::agents::AgentDef::builtin() };
        assert_eq!(teammate_model_for(Some(&defined), None, leader()), "claude-sonnet-5");
    }
}
