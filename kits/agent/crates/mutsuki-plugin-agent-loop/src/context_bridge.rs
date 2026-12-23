use std::time::{SystemTime, UNIX_EPOCH};

use mutsuki_agent_contracts::*;
use mutsuki_agent_sdk::{
    AgentContextBuildProtocol, AgentSessionAppendProtocol, completed_output, runtime_failure,
};
use mutsuki_runtime_sdk::contracts::{RunnerResult, ScalarValue, Task};
use mutsuki_runtime_sdk::{AsyncRunnerContext, RuntimeResult};

use crate::plugin::PLUGIN_ID;

pub(crate) struct PreparedModelContext {
    pub(crate) messages: Vec<AgentMessage>,
    pub(crate) usage: AgentUsage,
    pub(crate) cost_microunits: u64,
}

pub(crate) struct PendingToolBatch {
    pub(crate) tool_calls: Vec<AgentToolCall>,
    pub(crate) approvals: Vec<PermissionRequest>,
    pub(crate) interactions: Vec<InteractionRequest>,
    pub(crate) continuation: Option<PendingRunContinuation>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingRunContinuation {
    pub(crate) next_step_index: u32,
    pub(crate) max_steps: u32,
    pub(crate) budget: AgentRunBudget,
    pub(crate) usage: AgentUsage,
    pub(crate) cost_microunits: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) output_resource: Option<ResourceRef>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct InteractionResumeReceipt {
    pub(crate) resolutions: Vec<InteractionResolution>,
    pub(crate) continuation: PendingRunContinuation,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ToolExecutionResumeReceipt {
    pub(crate) turn_id: String,
    pub(crate) call_ids: Vec<String>,
    pub(crate) continuation: PendingRunContinuation,
}

pub(crate) fn effective_session_version(event_sequence: u64, message_count: usize) -> u64 {
    event_sequence.max(message_count as u64)
}

pub(crate) fn cache_policy_for_profile(
    profile: Option<&AgentRuntimeProfile>,
) -> Option<ContextCachePolicy> {
    profile
        .filter(|profile| profile.context.cache_policy.enabled)
        .map(|profile| profile.context.cache_policy.clone())
}

// `temperature` is an `f32` in the contract; metadata carries JSON numbers.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn build_model_generate_request(
    model: &str,
    model_messages: &[AgentMessage],
    budget: &AgentRunBudget,
    usage: &AgentUsage,
    request: &AgentRunRequest,
    profile: Option<&AgentRuntimeProfile>,
    turn_id: &str,
    tools: Vec<AgentToolDescriptor>,
) -> AgentModelGenerateRequest {
    let metadata_temperature = request
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("temperature"))
        .and_then(serde_json::Value::as_f64)
        .filter(|val| val.is_finite())
        .map(|val| val as f32);
    let metadata_max_output_tokens = request
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("max_output_tokens"))
        .and_then(serde_json::Value::as_u64)
        .filter(|val| *val > 0);
    let budget_remaining = budget
        .max_total_tokens
        .map(|limit| limit.saturating_sub(usage.total_tokens));
    let max_output_tokens = match (metadata_max_output_tokens, budget_remaining) {
        (Some(explicit), Some(remaining)) => Some(explicit.min(remaining.max(1))),
        (Some(explicit), None) => Some(explicit),
        (None, Some(remaining)) => Some(remaining),
        (None, None) => None,
    };
    AgentModelGenerateRequest {
        model: model.to_owned(),
        messages: model_messages.to_vec(),
        temperature: metadata_temperature,
        max_output_tokens,
        provider_hint: request.provider_hint.clone(),
        metadata: request.metadata.clone(),
        result_protocol_id: None,
        result_context: None,
        session_id: request.session_id.clone(),
        turn_id: Some(turn_id.to_owned()),
        tools,
        tools_explicit: true,
        cache_policy: cache_policy_for_profile(profile),
    }
}

pub(crate) fn context_build_request(
    request: &AgentRunRequest,
    messages: Vec<AgentMessage>,
    turn_id: String,
    compaction: Option<AgentContextCompactionConfig>,
    profile: Option<&AgentRuntimeProfile>,
    session_version: Option<SessionVersion>,
) -> AgentContextBuildRequest {
    let last_user = messages
        .iter()
        .rev()
        .find(|message| message.role == AgentRole::User)
        .map(|message| message.content.clone())
        .filter(|content| !content.trim().is_empty());
    let mut build = AgentContextBuildRequest::new(request.profile_id.clone(), messages);
    build.session_id = request.session_id.clone();
    build.turn_id = Some(turn_id);
    build.max_context_tokens = request.budget.max_context_tokens;
    build.compaction = compaction;
    build.metadata = request.metadata.clone();
    build.session_version = session_version;
    let Some(profile) = profile else {
        return build;
    };
    build.system_instructions = profile.system_instructions.clone();
    build.prompt_fragments = profile.prompt_fragments.clone();
    build.memory_query = last_user.clone();
    build.providers = profile
        .context
        .provider_ids
        .iter()
        .map(|provider_id| ContextProviderSpec {
            provider_id: provider_id.clone(),
            priority: ContextPriority::Normal,
            required: false,
            input: profile.context.provider_options.clone(),
            query: last_user.clone(),
        })
        .collect();
    if let (Some(tenant_id), Some(workspace_id), Some(query)) = (
        profile.knowledge.tenant_id.clone(),
        profile.knowledge.workspace_id.clone(),
        last_user,
    ) {
        build.knowledge = Some(RetrievalQuery {
            query,
            tenant_id,
            workspace_id,
            collection_ids: profile.knowledge.collection_allowlist.clone(),
            top_k: 8,
            hybrid: false,
            rerank: false,
            max_excerpt_chars: Some(512),
        });
    }
    build.discover_skills = profile.skill.discover_enabled();
    build.skill_ids = profile
        .skill
        .allowlist
        .clone()
        .filter(|ids| !ids.is_empty());
    build.begin_dialogs = profile.begin_dialogs.clone();
    build
}

pub(crate) async fn rebuild_model_context(
    ctx: &AsyncRunnerContext,
    request: &AgentRunRequest,
    turn_id: &str,
    compaction: Option<AgentContextCompactionConfig>,
    messages: &[AgentMessage],
    profile: Option<&AgentRuntimeProfile>,
    session_version: Option<SessionVersion>,
) -> AgentResult<PreparedModelContext> {
    let outcome = ctx
        .call::<AgentContextBuildProtocol>(context_build_request(
            request,
            messages.to_vec(),
            turn_id.to_owned(),
            compaction,
            profile,
            session_version,
        ))
        .await
        .map_err(runtime_agent_error)?;
    let context: AgentContext =
        completed_output(PLUGIN_ID, ctx.task_id(), outcome).map_err(runtime_agent_error)?;
    Ok(PreparedModelContext {
        messages: context.model_messages(),
        usage: context.preparation_usage,
        cost_microunits: context.preparation_cost_microunits,
    })
}

pub(crate) fn unresolved_started_tool_calls_with_version(
    events: &[AgentEventEnvelope],
    turn_id: Option<&str>,
) -> (Vec<AgentToolCall>, u64) {
    let mut pending = std::collections::BTreeMap::new();
    let mut max_started_sequence = 0_u64;
    for envelope in events
        .iter()
        .filter(|event| event.meta.turn_id.as_deref() == turn_id)
    {
        match &envelope.event {
            AgentEvent::ToolCallStarted {
                call_id,
                name,
                input,
                ..
            } => {
                max_started_sequence = max_started_sequence.max(envelope.sequence);
                pending.insert(
                    call_id.clone(),
                    (
                        envelope.sequence,
                        AgentToolCall {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                        },
                    ),
                );
            }
            AgentEvent::ToolCallCompleted { call_id, .. } => {
                pending.remove(call_id);
            }
            _ => {}
        }
    }
    let unresolved_sequence = pending
        .values()
        .map(|(sequence, _)| *sequence)
        .max()
        .unwrap_or(max_started_sequence);
    let calls = pending.into_values().map(|(_, call)| call).collect();
    (calls, unresolved_sequence)
}

#[cfg(test)]
pub(crate) fn unresolved_started_tool_calls(
    events: &[AgentEventEnvelope],
    turn_id: Option<&str>,
) -> Vec<AgentToolCall> {
    unresolved_started_tool_calls_with_version(events, turn_id).0
}

pub(crate) fn run_continuation(
    messages: &[AgentMessage],
) -> AgentResult<Option<PendingRunContinuation>> {
    messages
        .iter()
        .rev()
        .find(|message| message.role == AgentRole::Assistant)
        .and_then(|message| message.metadata.as_ref())
        .and_then(|metadata| metadata.get("run_continuation"))
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| AgentError::invalid_input(error.to_string()))
}

pub(crate) fn tool_execution_resume_receipt(
    messages: &[AgentMessage],
) -> AgentResult<Option<ToolExecutionResumeReceipt>> {
    messages
        .last()
        .filter(|message| message.role == AgentRole::Tool)
        .and_then(|message| message.metadata.as_ref())
        .and_then(|metadata| metadata.get("tool_execution_resume_receipt"))
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| AgentError::invalid_input(error.to_string()))
}

pub(crate) fn attach_tool_execution_resume_receipt(
    messages: &mut [AgentMessage],
    receipt: &ToolExecutionResumeReceipt,
) -> AgentResult<()> {
    let metadata = messages
        .last_mut()
        .filter(|message| message.role == AgentRole::Tool)
        .and_then(|message| message.metadata.as_mut())
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| AgentError::invalid_input("tool result metadata must be an object"))?;
    metadata.insert(
        "tool_execution_resume_receipt".into(),
        serde_json::to_value(receipt)
            .map_err(|error| AgentError::invalid_input(error.to_string()))?,
    );
    Ok(())
}

pub(crate) fn interaction_resume_receipt(
    messages: &[AgentMessage],
) -> AgentResult<Option<InteractionResumeReceipt>> {
    messages
        .last()
        .filter(|message| message.role == AgentRole::Tool)
        .and_then(|message| message.metadata.as_ref())
        .and_then(|metadata| metadata.get("interaction_resume_receipt"))
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| AgentError::invalid_input(error.to_string()))
}

pub(crate) fn attach_interaction_resume_receipt(
    messages: &mut [AgentMessage],
    receipt: &InteractionResumeReceipt,
) -> AgentResult<()> {
    let metadata = messages
        .last_mut()
        .filter(|message| message.role == AgentRole::Tool)
        .and_then(|message| message.metadata.as_mut())
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| {
            AgentError::invalid_input("interaction result metadata must be an object")
        })?;
    metadata.insert(
        "interaction_resume_receipt".into(),
        serde_json::to_value(receipt)
            .map_err(|error| AgentError::invalid_input(error.to_string()))?,
    );
    Ok(())
}

pub(crate) fn attach_run_continuation(
    messages: &mut [AgentMessage],
    continuation: &PendingRunContinuation,
) -> AgentResult<()> {
    let metadata = messages
        .last_mut()
        .filter(|message| message.role == AgentRole::Assistant)
        .and_then(|message| message.metadata.as_mut())
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| AgentError::invalid_input("pending action metadata must be an object"))?;
    metadata.insert(
        "run_continuation".into(),
        serde_json::to_value(continuation)
            .map_err(|error| AgentError::invalid_input(error.to_string()))?,
    );
    Ok(())
}

pub(crate) fn validate_resume_request(
    persisted_messages: &[AgentMessage],
    request: &AgentRunRequest,
    ambiguous_tool_calls: &[AgentToolCall],
) -> AgentResult<()> {
    if !ambiguous_tool_calls.is_empty() {
        if !request.messages.is_empty() {
            return Err(AgentError::new(
                "agent.tool.recovery_messages_not_allowed",
                "an interrupted tool batch must be resolved before appending new user messages",
            ));
        }
        if !request.permission_decisions.is_empty() {
            return Err(AgentError::new(
                "agent.tool.recovery_invalid_resume",
                "an interrupted tool batch cannot be resumed with permission decisions",
            ));
        }
        return Ok(());
    }
    let Some(pending) = pending_tool_batch(persisted_messages)? else {
        if !request.interaction_resolutions.is_empty() {
            if let Some(receipt) = interaction_resume_receipt(persisted_messages)? {
                if receipt.resolutions == request.interaction_resolutions
                    && request.messages.is_empty()
                    && receipt.resolutions.iter().all(|resolution| {
                        request.turn_id.as_deref() == Some(resolution.turn_id.as_str())
                            && request.session_id.as_deref() == Some(resolution.session_id.as_str())
                    })
                {
                    return Ok(());
                }
                return Err(AgentError::new(
                    "agent.interaction.idempotency_conflict",
                    "interaction retry does not match the committed resolution receipt",
                ));
            }
            return Err(AgentError::new(
                "agent.interaction.not_pending",
                "interaction resolutions require a pending interaction",
            ));
        }
        if !request.permission_decisions.is_empty() {
            return Err(AgentError::new(
                "agent.approval.not_pending",
                "permission decisions require a pending approval",
            ));
        }
        return Ok(());
    };
    if !request.messages.is_empty() {
        return Err(AgentError::new(
            "agent.run.resume_messages_not_allowed",
            "a waiting turn must be resumed without appending new user messages",
        ));
    }
    if !pending.interactions.is_empty() {
        if !request.permission_decisions.is_empty() {
            return Err(AgentError::new(
                "agent.interaction.invalid_resume",
                "an interaction cannot be resumed with permission decisions",
            ));
        }
        let turn_id = &pending.interactions[0].turn_id;
        if request.turn_id.as_deref() != Some(turn_id.as_str())
            || pending
                .interactions
                .iter()
                .any(|interaction| interaction.turn_id != *turn_id)
        {
            return Err(AgentError::new(
                "agent.interaction.stale",
                "interaction resume must bind the pending turn",
            ));
        }
    } else {
        if !request.interaction_resolutions.is_empty() {
            return Err(AgentError::new(
                "agent.approval.invalid_resume",
                "an approval cannot be resumed with interaction resolutions",
            ));
        }
        let turn_id = &pending.approvals[0].turn_id;
        if request.turn_id.as_deref() != Some(turn_id.as_str())
            || pending
                .approvals
                .iter()
                .any(|approval| approval.turn_id != *turn_id)
        {
            return Err(AgentError::new(
                "agent.approval.stale",
                "approval resume must bind the pending turn",
            ));
        }
    }
    Ok(())
}

pub(crate) fn pending_tool_batch(
    messages: &[AgentMessage],
) -> AgentResult<Option<PendingToolBatch>> {
    let Some(metadata) = messages
        .last()
        .filter(|message| message.role == AgentRole::Assistant)
        .and_then(|message| message.metadata.as_ref())
    else {
        return Ok(None);
    };
    let approvals = metadata
        .get("pending_approvals")
        .cloned()
        .map(serde_json::from_value::<Vec<PermissionRequest>>)
        .transpose()
        .map_err(|error| AgentError::invalid_input(error.to_string()))?
        .unwrap_or_default();
    let interactions = metadata
        .get("pending_interactions")
        .cloned()
        .map(serde_json::from_value::<Vec<InteractionRequest>>)
        .transpose()
        .map_err(|error| AgentError::invalid_input(error.to_string()))?
        .unwrap_or_default();
    let continuation = metadata
        .get("run_continuation")
        .cloned()
        .map(serde_json::from_value::<PendingRunContinuation>)
        .transpose()
        .map_err(|error| AgentError::invalid_input(error.to_string()))?;
    if approvals.is_empty() && interactions.is_empty() {
        return Ok(None);
    }
    if !approvals.is_empty() && !interactions.is_empty() {
        return Err(AgentError::new(
            "agent.interaction.invalid_pending_batch",
            "one assistant tool batch cannot wait for approval and user interaction together",
        ));
    }
    let calls = metadata
        .get("tool_calls")
        .cloned()
        .ok_or_else(|| AgentError::invalid_input("pending action is missing tool calls"))
        .and_then(|calls| {
            serde_json::from_value::<Vec<AgentToolCall>>(calls)
                .map_err(|error| AgentError::invalid_input(error.to_string()))
        })?;
    Ok(Some(PendingToolBatch {
        tool_calls: calls,
        approvals,
        interactions,
        continuation,
    }))
}

pub(crate) struct RunEventPublisher<'a> {
    ctx: &'a AsyncRunnerContext,
    session_id: Option<String>,
    turn_id: String,
    sequence: u64,
    events: Vec<AgentEventEnvelope>,
}

impl<'a> RunEventPublisher<'a> {
    pub(crate) fn new(
        ctx: &'a AsyncRunnerContext,
        session_id: Option<String>,
        turn_id: String,
        sequence: u64,
    ) -> Self {
        Self {
            ctx,
            session_id,
            turn_id,
            sequence,
            events: Vec::new(),
        }
    }

    pub(crate) fn turn_id(&self) -> &str {
        &self.turn_id
    }

    pub(crate) fn current_sequence(&self) -> u64 {
        self.sequence
    }

    pub(crate) fn len(&self) -> usize {
        self.events.len()
    }

    pub(crate) fn after(&self, index: usize) -> &[AgentEventEnvelope] {
        &self.events[index..]
    }

    pub(crate) fn into_events(self) -> Vec<AgentEventEnvelope> {
        self.events
    }

    pub(crate) async fn emit(&mut self, event: AgentEvent, summary: &str) -> AgentResult<()> {
        self.commit(Vec::new(), vec![(event, summary.to_string())])
            .await
    }

    pub(crate) async fn commit(
        &mut self,
        messages: Vec<AgentMessage>,
        events: Vec<(AgentEvent, String)>,
    ) -> AgentResult<()> {
        let envelopes = events
            .into_iter()
            .map(|(event, summary)| self.envelope(event, &summary))
            .collect::<Vec<_>>();
        if let Some(session_id) = &self.session_id {
            let outcome = self
                .ctx
                .call::<AgentSessionAppendProtocol>(AgentSessionAppendRequest {
                    session_id: session_id.clone(),
                    messages,
                    events: envelopes.clone(),
                    advance_turn: false,
                })
                .await
                .map_err(runtime_agent_error)?;
            let _: AgentSession = completed_output(PLUGIN_ID, self.ctx.task_id(), outcome)
                .map_err(runtime_agent_error)?;
        }
        self.events.extend(envelopes);
        Ok(())
    }

    pub(crate) fn queue(&mut self, event: AgentEvent, summary: &str) {
        let envelope = self.envelope(event, summary);
        self.events.push(envelope);
    }

    fn envelope(&mut self, event: AgentEvent, summary: &str) -> AgentEventEnvelope {
        self.sequence = self.sequence.saturating_add(1);
        let mut meta = AgentEventMeta::new(format!("{}:{}", self.turn_id, self.sequence), summary)
            .with_turn(&self.turn_id);
        meta.timestamp_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        AgentEventEnvelope {
            session_id: self.session_id.clone().unwrap_or_default(),
            sequence: self.sequence,
            meta,
            event,
        }
    }
}

pub(crate) fn append_callback(
    task: &Task,
    result: &mut RunnerResult,
    callback_protocol: Option<String>,
    context: Option<serde_json::Value>,
    session_id: Option<String>,
    run_result: AgentRunResult,
) -> RuntimeResult<()> {
    let Some(protocol_id) = callback_protocol else {
        return Ok(());
    };
    if protocol_id.trim().is_empty() || protocol_id == AGENT_RUN_PROTOCOL {
        return Err(runtime_failure(
            PLUGIN_ID,
            &task.task_id,
            AgentError::invalid_input("result_protocol_id must be non-empty and non-recursive"),
        ));
    }
    let mut callback = Task::new(
        format!("{}:result", task.task_id),
        protocol_id,
        serde_json::to_value(AgentRunResultCallback {
            result: run_result,
            context,
            session_id,
        })
        .map_err(|error| {
            runtime_failure(
                PLUGIN_ID,
                &task.task_id,
                AgentError::invalid_input(error.to_string()),
            )
        })?,
    );
    callback.trace_id = task.trace_id.clone();
    callback.correlation_id = task.correlation_id.clone();
    callback.registry_generation = task.registry_generation;
    result.tasks.push(callback);
    Ok(())
}

pub(crate) fn runtime_agent_error(error: mutsuki_runtime_sdk::RuntimeFailure) -> AgentError {
    let runtime = error.error();
    AgentError::new(
        runtime.code.clone(),
        match runtime.evidence.get("message") {
            Some(ScalarValue::String(message)) => message.clone(),
            _ => runtime.route.clone(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::{
        append_interaction_results, attach_pending_interactions, tool_recovery_interactions,
    };

    fn interaction(id: &str) -> InteractionRequest {
        InteractionRequest {
            session_id: "session".into(),
            turn_id: "turn".into(),
            version: 3,
            interaction_id: id.into(),
            kind: InteractionKind::Clarification,
            source_tool: Some("ask_user_question".into()),
            permission_mode: AgentPermissionMode::Ask,
            prompt: "Which target?".into(),
            options: serde_json::json!({ "options": ["A", "B"] }),
            context: None,
            details: None,
        }
    }

    fn resolution(id: &str, accepted: bool) -> InteractionResolution {
        InteractionResolution {
            session_id: "session".into(),
            turn_id: "turn".into(),
            version: 3,
            interaction_id: id.into(),
            accepted,
            response: serde_json::json!({ "answer": "A" }),
        }
    }

    fn waiting_interaction_messages() -> Vec<AgentMessage> {
        let call = AgentToolCall {
            call_id: "ask-1".into(),
            name: "ask_user_question".into(),
            input: serde_json::json!({ "question": "Which target?" }),
        };
        let mut assistant = AgentMessage::assistant(String::new());
        assistant.metadata = Some(serde_json::json!({ "tool_calls": [call] }));
        let mut messages = vec![assistant];
        attach_pending_interactions(&mut messages, &[interaction("ask-1")]).unwrap();
        messages
    }

    #[test]
    fn waiting_interaction_rejects_wrong_turn_new_messages_and_orphan_resolutions() {
        let messages = waiting_interaction_messages();
        let mut request = AgentRunRequest::new("profile", Vec::new());
        request.session_id = Some("session".into());
        request.turn_id = Some("turn".into());
        request.interaction_resolutions = vec![resolution("ask-1", true)];
        validate_resume_request(&messages, &request, &[]).unwrap();

        request.turn_id = Some("other-turn".into());
        assert_eq!(
            validate_resume_request(&messages, &request, &[])
                .unwrap_err()
                .code,
            "agent.interaction.stale"
        );
        request.turn_id = Some("turn".into());
        request.messages = vec![AgentMessage::user("start a new turn")];
        assert_eq!(
            validate_resume_request(&messages, &request, &[])
                .unwrap_err()
                .code,
            "agent.run.resume_messages_not_allowed"
        );
        request.messages.clear();
        assert_eq!(
            validate_resume_request(&[], &request, &[])
                .unwrap_err()
                .code,
            "agent.interaction.not_pending"
        );
    }

    #[test]
    fn committed_interaction_receipt_allows_only_identical_retry() {
        let mut messages = waiting_interaction_messages();
        let resolutions = vec![resolution("ask-1", true)];
        let mut steps = Vec::new();
        append_interaction_results(
            &mut messages,
            &[AgentToolCall {
                call_id: "ask-1".into(),
                name: "ask_user_question".into(),
                input: serde_json::json!({ "question": "Which target?" }),
            }],
            &resolutions,
            &mut steps,
            2,
        )
        .unwrap();
        attach_interaction_resume_receipt(
            &mut messages,
            &InteractionResumeReceipt {
                resolutions: resolutions.clone(),
                continuation: PendingRunContinuation {
                    next_step_index: 3,
                    max_steps: 5,
                    budget: AgentRunBudget::default(),
                    usage: AgentUsage::default(),
                    cost_microunits: 0,
                    output_resource: None,
                },
            },
        )
        .unwrap();

        let mut request = AgentRunRequest::new("profile", Vec::new());
        request.session_id = Some("session".into());
        request.turn_id = Some("turn".into());
        request.interaction_resolutions = resolutions;
        validate_resume_request(&messages, &request, &[]).unwrap();
        assert_eq!(
            interaction_resume_receipt(&messages)
                .unwrap()
                .unwrap()
                .continuation
                .next_step_index,
            3
        );

        request.interaction_resolutions[0].response = serde_json::json!({ "answer": "B" });
        assert_eq!(
            validate_resume_request(&messages, &request, &[])
                .unwrap_err()
                .code,
            "agent.interaction.idempotency_conflict"
        );
    }

    #[test]
    fn unresolved_tool_start_is_scoped_by_turn_and_closed_only_by_matching_completion() {
        let event = |sequence, turn_id: &str, event| AgentEventEnvelope {
            session_id: "session".into(),
            sequence,
            meta: AgentEventMeta::new(format!("event-{sequence}"), "tool").with_turn(turn_id),
            event,
        };
        let events = vec![
            event(
                1,
                "turn-a",
                AgentEvent::ToolCallStarted {
                    turn_id: "turn-a".into(),
                    call_id: "call-a".into(),
                    name: "shell".into(),
                    input: serde_json::json!({"command": "publish"}),
                },
            ),
            event(
                2,
                "turn-b",
                AgentEvent::ToolCallStarted {
                    turn_id: "turn-b".into(),
                    call_id: "call-b".into(),
                    name: "read".into(),
                    input: serde_json::json!({"path": "README.md"}),
                },
            ),
            event(
                3,
                "turn-b",
                AgentEvent::ToolCallCompleted {
                    turn_id: "turn-b".into(),
                    call_id: "call-b".into(),
                    summary: "read".into(),
                    details: None,
                },
            ),
        ];

        let (pending, sequence) =
            unresolved_started_tool_calls_with_version(&events, Some("turn-a"));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].call_id, "call-a");
        assert_eq!(sequence, 1);
        assert!(unresolved_started_tool_calls(&events, Some("turn-b")).is_empty());
    }

    #[test]
    fn interrupted_tool_batch_rejects_new_messages_and_exposes_recovery_choices() {
        let call = AgentToolCall {
            call_id: "call-side-effect".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "publish"}),
        };
        let mut request = AgentRunRequest::new("profile", vec![AgentMessage::user("retry")]);
        request.session_id = Some("session".into());
        request.turn_id = Some("turn".into());
        assert_eq!(
            validate_resume_request(&[], &request, std::slice::from_ref(&call))
                .unwrap_err()
                .code,
            "agent.tool.recovery_messages_not_allowed"
        );
        request.messages.clear();
        validate_resume_request(&[], &request, std::slice::from_ref(&call)).unwrap();
        let interactions = tool_recovery_interactions(&request, 4, &[call]).unwrap();
        assert_eq!(interactions.len(), 1);
        assert_eq!(interactions[0].kind, InteractionKind::Custom);
        assert_eq!(
            interactions[0].options["recovery"],
            "ambiguous_tool_execution"
        );
        assert_eq!(
            interactions[0].options["choices"].as_array().unwrap().len(),
            2
        );
        let resolved = resolution("call-side-effect", true);
        let events =
            crate::plugin::interaction_resolution_events("turn", std::slice::from_ref(&resolved));
        assert!(matches!(
            &events[0].0,
            AgentEvent::InteractionResolved {
                turn_id,
                resolution
            } if turn_id == "turn" && resolution == &resolved
        ));
    }

    #[test]
    fn cache_policy_propagates_to_model_generate_request_when_enabled() {
        let mut profile = mutsuki_agent_services::AgentRuntimeProfileBuilder::new("coding")
            .mode(AgentRuntimeMode::Test)
            .provider(AgentProviderInstance {
                instance_id: "primary".into(),
                adapter_id: "openai-compatible".into(),
                credential_ref: None,
                capability_tags: Vec::new(),
                endpoint_profile: None,
                test_only: true,
            })
            .adapter(AgentProtocolAdapterSelection {
                protocol_family: "openai-compatible".into(),
                adapter_id: "openai-compatible".into(),
                provider_instance_id: "primary".into(),
                model: "gpt-5.4".into(),
                fallback_provider_instance_ids: Vec::new(),
            })
            .context_policy(AgentContextPolicy {
                cache_policy: ContextCachePolicy {
                    enabled: true,
                    deterministic_tool_order: true,
                    anthropic_ephemeral_breakpoints: true,
                    cache_key_prefix: Some("lilia-v2".into()),
                },
                ..AgentContextPolicy::default()
            })
            .build()
            .expect("test profile builds");
        let request = AgentRunRequest::new("coding", vec![AgentMessage::user("hi")]);
        let generated = build_model_generate_request(
            "gpt-5.4",
            &[AgentMessage::user("hi")],
            &AgentRunBudget::default(),
            &AgentUsage::default(),
            &request,
            Some(&profile),
            "turn-test",
            Vec::new(),
        );
        assert_eq!(
            generated.cache_policy,
            Some(profile.context.cache_policy.clone())
        );

        profile.context.cache_policy.enabled = false;
        let disabled = build_model_generate_request(
            "gpt-5.4",
            &[AgentMessage::user("hi")],
            &AgentRunBudget::default(),
            &AgentUsage::default(),
            &request,
            Some(&profile),
            "turn-test",
            Vec::new(),
        );
        assert_eq!(disabled.cache_policy, None);
    }

    #[test]
    fn effective_session_version_tracks_monotonic_event_sequence_beyond_message_count() {
        // When ContextInjected or StepState events advance sequence without adding messages,
        // version still uses the monotonic event sequence.
        assert_eq!(effective_session_version(7, 2), 7);
        // On ephemeral runs without event commits, message count remains a non-zero floor.
        assert_eq!(effective_session_version(0, 3), 3);
    }

    #[test]
    fn context_build_request_forwards_latest_user_query_to_providers() {
        let profile = mutsuki_agent_services::AgentRuntimeProfileBuilder::new("search")
            .mode(AgentRuntimeMode::Test)
            .provider(AgentProviderInstance {
                instance_id: "primary".into(),
                adapter_id: "openai-compatible".into(),
                credential_ref: None,
                capability_tags: Vec::new(),
                endpoint_profile: None,
                test_only: true,
            })
            .adapter(AgentProtocolAdapterSelection {
                protocol_family: "openai-compatible".into(),
                adapter_id: "openai-compatible".into(),
                provider_instance_id: "primary".into(),
                model: "gpt-4.1".into(),
                fallback_provider_instance_ids: Vec::new(),
            })
            .context_policy(AgentContextPolicy {
                provider_ids: vec!["provider.memory".into(), "provider.rag".into()],
                ..AgentContextPolicy::default()
            })
            .build()
            .expect("test profile builds");
        let messages = vec![
            AgentMessage::user("earlier query"),
            AgentMessage::assistant("earlier answer"),
            AgentMessage::user("latest search query"),
        ];
        let request = AgentRunRequest::new("search", messages.clone());
        let build = context_build_request(
            &request,
            messages,
            "turn-2".into(),
            None,
            Some(&profile),
            Some(SessionVersion(2)),
        );
        assert_eq!(build.providers.len(), 2);
        assert_eq!(
            build.providers[0].query.as_deref(),
            Some("latest search query")
        );
        assert_eq!(
            build.providers[1].query.as_deref(),
            Some("latest search query")
        );
    }
}
