use mutsuki_agent_contracts::*;
use mutsuki_agent_sdk::{
    AgentContextBuildProtocol, AgentModelGenerateProtocol, AgentModelStreamProtocol,
    AgentRunProtocol, AgentSessionAppendProtocol, AgentSessionGetProtocol,
    AgentToolExecuteProtocol, AgentToolListProtocol, completed_output, orchestration_runner,
    result_event, runtime_failure, task_payload, unsupported_protocol,
};
use mutsuki_agent_services::AgentLoop;
use mutsuki_runtime_sdk::contracts::{RunnerResult, Task};
use mutsuki_runtime_sdk::{
    AsyncRunnerContext, PluginBuilder, RuntimeClientRef, RuntimeResult, TaskAwaitRunnerAdapter,
};

use crate::approval::{
    ApprovalResolution, approval_requests, attach_pending_approvals, queue_full_mode_approvals,
    resolve_approvals,
};
use crate::context_bridge::{
    InteractionResumeReceipt, PendingRunContinuation, RunEventPublisher,
    ToolExecutionResumeReceipt, append_callback, attach_interaction_resume_receipt,
    attach_run_continuation, attach_tool_execution_resume_receipt, build_model_generate_request,
    context_build_request, effective_session_version, interaction_resume_receipt,
    pending_tool_batch, rebuild_model_context, run_continuation, runtime_agent_error,
    tool_execution_resume_receipt, unresolved_started_tool_calls_with_version,
    validate_resume_request,
};
use crate::interaction::{
    InteractionResolutionState, append_interaction_results, attach_pending_interactions,
    interaction_requests, resolve_interactions, tool_recovery_interactions,
};

pub const PLUGIN_ID: &str = "mutsuki.plugin.agent.loop";
pub const RUNNER_ID: &str = "mutsuki.agent.loop.runner";

pub fn plugin(client: RuntimeClientRef, agent_loop: AgentLoop) -> PluginBuilder {
    PluginBuilder::new(PLUGIN_ID)
        .protocol::<AgentRunProtocol>()
        .runner(Box::new(runner(client, agent_loop)))
}

pub fn runner(client: RuntimeClientRef, agent_loop: AgentLoop) -> TaskAwaitRunnerAdapter {
    let descriptor = orchestration_runner(RUNNER_ID, PLUGIN_ID)
        .accepts::<AgentRunProtocol>()
        .requires::<AgentSessionGetProtocol>()
        .requires::<AgentSessionAppendProtocol>()
        .requires::<AgentContextBuildProtocol>()
        .requires::<AgentModelGenerateProtocol>()
        .requires::<AgentModelStreamProtocol>()
        .requires::<AgentToolListProtocol>()
        .requires::<AgentToolExecuteProtocol>()
        .build();
    TaskAwaitRunnerAdapter::new(
        descriptor,
        client,
        Box::new(move |ctx, task| {
            let agent_loop = agent_loop.clone();
            Box::pin(async move { run_task(agent_loop, ctx, task).await })
        }),
    )
}

async fn run_task(
    agent_loop: AgentLoop,
    ctx: AsyncRunnerContext,
    task: Task,
) -> RuntimeResult<RunnerResult> {
    if task.protocol_id != AGENT_RUN_PROTOCOL {
        return Err(unsupported_protocol(PLUGIN_ID, &task));
    }
    let request: AgentRunRequest = task_payload(PLUGIN_ID, &task)?;
    let callback_protocol = request.result_protocol_id.clone();
    let callback_context = request.result_context.clone();
    let session_id = request.session_id.clone();
    let result = execute(agent_loop, ctx, request)
        .await
        .map_err(|error| runtime_failure(PLUGIN_ID, &task.task_id, error))?;
    let mut runner_result = result_event(
        task.task_id.clone(),
        "mutsuki.agent.run.completed",
        result.clone(),
    )?;
    append_callback(
        &task,
        &mut runner_result,
        callback_protocol,
        callback_context,
        session_id,
        result,
    )?;
    Ok(runner_result)
}

async fn execute(
    agent_loop: AgentLoop,
    ctx: AsyncRunnerContext,
    mut request: AgentRunRequest,
) -> AgentResult<AgentRunResult> {
    let model = agent_loop.validate(&request)?;
    let resuming_existing_turn = request.messages.is_empty();
    let _turn_lease = request
        .session_id
        .as_ref()
        .map(|session_id| {
            let turn_id = request
                .turn_id
                .clone()
                .unwrap_or_else(|| format!("task:{}", ctx.task_id()));
            agent_loop.acquire_turn(session_id, turn_id)
        })
        .transpose()?;
    let advances_turn = !request.messages.is_empty();
    let (
        mut persisted_message_count,
        event_sequence,
        ambiguous_tool_calls,
        ambiguous_tool_sequence,
        session_version,
    ) = if let Some(session_id) = &request.session_id {
        let outcome = ctx
            .call::<AgentSessionGetProtocol>(AgentSessionGetRequest {
                session_id: session_id.clone(),
            })
            .await
            .map_err(runtime_agent_error)?;
        let session: AgentSession =
            completed_output(PLUGIN_ID, ctx.task_id(), outcome).map_err(runtime_agent_error)?;
        if session.profile_id != request.profile_id {
            return Err(AgentError::invalid_input(format!(
                "session profile `{}` does not match requested profile `{}`",
                session.profile_id, request.profile_id
            )));
        }
        let (ambiguous_tool_calls, ambiguous_tool_sequence) =
            unresolved_started_tool_calls_with_version(&session.events, request.turn_id.as_deref());
        validate_resume_request(&session.messages, &request, &ambiguous_tool_calls)?;
        let persisted_message_count = session.messages.len();
        let session_version = SessionVersion(session.next_event_sequence);
        let mut messages = session.messages;
        messages.append(&mut request.messages);
        request.messages = messages;
        (
            persisted_message_count,
            session.next_event_sequence,
            ambiguous_tool_calls,
            ambiguous_tool_sequence,
            Some(session_version),
        )
    } else {
        validate_resume_request(&[], &request, &[])?;
        (0, 0, Vec::new(), 0, None)
    };

    let new_user_messages = request.messages[persisted_message_count..]
        .iter()
        .filter(|message| message.role == AgentRole::User)
        .cloned()
        .collect::<Vec<_>>();

    let turn_id = request
        .turn_id
        .clone()
        .unwrap_or_else(|| format!("turn:ephemeral:{}", event_sequence.saturating_add(1)));
    let profile = agent_loop.profile(&request.profile_id)?;
    let compaction = profile
        .as_ref()
        .and_then(|profile| profile.context.compaction_service.clone())
        .filter(|service_id| !service_id.trim().is_empty())
        .map(|service_id| AgentContextCompactionConfig {
            service_id,
            model: model.clone(),
            provider_hint: request.provider_hint.clone(),
        });

    let outcome = ctx
        .call::<AgentContextBuildProtocol>(context_build_request(
            &request,
            request.messages.clone(),
            turn_id.clone(),
            if resuming_existing_turn {
                None
            } else {
                compaction.clone()
            },
            profile.as_ref(),
            session_version,
        ))
        .await
        .map_err(runtime_agent_error)?;
    let context: AgentContext =
        completed_output(PLUGIN_ID, ctx.task_id(), outcome).map_err(runtime_agent_error)?;
    let preparation_usage = context.preparation_usage.clone();
    let preparation_cost_microunits = context.preparation_cost_microunits;
    let model_messages = context.model_messages();
    let injections = context.injections;

    let mut events = RunEventPublisher::new(
        &ctx,
        request.session_id.clone(),
        turn_id.clone(),
        event_sequence,
    );
    events
        .emit(
            AgentEvent::TurnState {
                turn_id: turn_id.clone(),
                status: "running".into(),
            },
            "turn started",
        )
        .await?;
    for injection in injections {
        events
            .emit(
                AgentEvent::ContextInjected {
                    turn_id: turn_id.clone(),
                    text: injection.text,
                    provenance: injection.provenance,
                    placement: injection.placement,
                },
                "context injected",
            )
            .await?;
    }
    for message in new_user_messages {
        events
            .emit(
                AgentEvent::UserMessage {
                    turn_id: turn_id.clone(),
                    content: message.content,
                    metadata: message.metadata,
                },
                "user message",
            )
            .await?;
    }
    let mut result = match execute_run(
        ModelContextRouting {
            model,
            compaction,
            preparation_usage,
            preparation_cost_microunits,
            profile,
        },
        &ctx,
        &request,
        model_messages,
        &mut events,
        &mut persisted_message_count,
        resuming_existing_turn,
        ambiguous_tool_calls,
        ambiguous_tool_sequence,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            events
                .emit(
                    AgentEvent::TurnState {
                        turn_id,
                        status: "failed".into(),
                    },
                    "turn failed",
                )
                .await?;
            return Err(error);
        }
    };
    let final_event_start = events.len();
    for approval in &result.pending_approvals {
        events.queue(
            AgentEvent::ApprovalRequest {
                request: approval.clone(),
            },
            "approval requested",
        );
    }
    for interaction in &result.pending_interactions {
        events.queue(
            AgentEvent::InteractionRequested {
                turn_id: turn_id.clone(),
                interaction: interaction.clone(),
            },
            "interaction requested",
        );
    }
    events.queue(
        AgentEvent::Usage {
            turn_id: turn_id.clone(),
            usage: result.usage.clone(),
        },
        "usage updated",
    );
    if result.status == AgentRunStatus::Completed {
        let summary = result
            .messages
            .iter()
            .rev()
            .find(|message| message.role == AgentRole::Assistant)
            .map(|message| message.content.clone())
            .unwrap_or_default();
        events.queue(
            AgentEvent::FinalResponse {
                turn_id: turn_id.clone(),
                summary,
                result: result.output_resource.clone(),
            },
            "turn completed",
        );
    }
    let status = match result.status {
        AgentRunStatus::Completed => "completed",
        AgentRunStatus::WaitingApproval => "waiting_approval",
        AgentRunStatus::WaitingInteraction => "waiting_interaction",
        AgentRunStatus::BudgetExceeded => "budget_exceeded",
        AgentRunStatus::Cancelled => "cancelled",
        AgentRunStatus::Failed => "failed",
    };
    events.queue(
        AgentEvent::TurnState {
            turn_id,
            status: status.into(),
        },
        "turn state changed",
    );
    if let Some(session_id) = &request.session_id {
        let outcome = ctx
            .call::<AgentSessionAppendProtocol>(AgentSessionAppendRequest {
                session_id: session_id.clone(),
                messages: result.messages[persisted_message_count..].to_vec(),
                events: events.after(final_event_start).to_vec(),
                advance_turn: advances_turn,
            })
            .await
            .map_err(runtime_agent_error)?;
        let _: AgentSession =
            completed_output(PLUGIN_ID, ctx.task_id(), outcome).map_err(runtime_agent_error)?;
    }
    result.events = events.into_events();
    Ok(result)
}

struct ModelContextRouting {
    model: String,
    compaction: Option<AgentContextCompactionConfig>,
    preparation_usage: AgentUsage,
    preparation_cost_microunits: u64,
    profile: Option<AgentRuntimeProfile>,
}

#[allow(clippy::too_many_arguments)]
async fn execute_run(
    routing: ModelContextRouting,
    ctx: &AsyncRunnerContext,
    request: &AgentRunRequest,
    mut model_messages: Vec<AgentMessage>,
    events: &mut RunEventPublisher<'_>,
    persisted_message_count: &mut usize,
    resuming_existing_turn: bool,
    ambiguous_tool_calls: Vec<AgentToolCall>,
    ambiguous_tool_sequence: u64,
) -> AgentResult<AgentRunResult> {
    let ModelContextRouting {
        model,
        compaction,
        preparation_usage,
        preparation_cost_microunits,
        profile,
    } = routing;
    let permission_policy = profile
        .as_ref()
        .map(|profile| profile.permissions.clone())
        .unwrap_or_default();
    let approval_denial_policy = effective_approval_denial_policy(request, profile.as_ref());
    let mut messages = request.messages.clone();
    let mut model_synced_message_count = if resuming_existing_turn {
        0
    } else {
        messages.len()
    };
    let mut steps = Vec::new();
    if let Some(compaction) = model_messages.iter().find_map(|message| {
        message
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("context_compaction"))
            .cloned()
    }) {
        steps.push(AgentStepRecord {
            step_index: 0,
            kind: "context_compaction".into(),
            detail: Some(compaction),
        });
    }
    let mut usage = preparation_usage.clone();
    let mut cost_microunits = preparation_cost_microunits;
    let mut output_resource = None;
    let mut first_model_step = 0;
    let mut max_steps = request.max_steps;
    let mut budget = request.budget.clone();
    if !ambiguous_tool_calls.is_empty() {
        let continuation = run_continuation(&messages)?.unwrap_or_else(|| PendingRunContinuation {
            next_step_index: 1,
            max_steps: request.max_steps,
            budget: request.budget.clone(),
            usage: AgentUsage::default(),
            cost_microunits: 0,
            output_resource: None,
        });
        first_model_step = continuation.next_step_index;
        max_steps = continuation.max_steps;
        budget = continuation.budget.clone();
        usage = continuation.usage.clone();
        usage.add(&preparation_usage);
        cost_microunits = continuation
            .cost_microunits
            .saturating_add(preparation_cost_microunits);
        output_resource = continuation.output_resource.clone();
        let action_step_index = first_model_step.saturating_sub(1);
        let recovery_version = effective_session_version(ambiguous_tool_sequence, messages.len());
        let pending = tool_recovery_interactions(request, recovery_version, &ambiguous_tool_calls)?;
        match resolve_interactions(&pending, &request.interaction_resolutions)? {
            InteractionResolutionState::Waiting => {
                return Ok(waiting_interaction_result(
                    messages,
                    steps,
                    usage,
                    cost_microunits,
                    output_resource,
                    pending,
                ));
            }
            InteractionResolutionState::Ready {
                resolutions,
                cancelled,
            } => {
                let appended_from = messages.len();
                append_interaction_results(
                    &mut messages,
                    &ambiguous_tool_calls,
                    &resolutions,
                    &mut steps,
                    action_step_index,
                )?;
                attach_interaction_resume_receipt(
                    &mut messages,
                    &InteractionResumeReceipt {
                        resolutions: resolutions.clone(),
                        continuation: continuation.clone(),
                    },
                )?;
                attach_tool_execution_resume_receipt(
                    &mut messages,
                    &ToolExecutionResumeReceipt {
                        turn_id: events.turn_id().to_owned(),
                        call_ids: ambiguous_tool_calls
                            .iter()
                            .map(|call| call.call_id.clone())
                            .collect(),
                        continuation: continuation.clone(),
                    },
                )?;
                let mut recovery_events =
                    interaction_resolution_events(events.turn_id(), &resolutions);
                recovery_events.extend(tool_completion_events(
                    events.turn_id(),
                    &ambiguous_tool_calls,
                    "中断恢复已由用户确认",
                ));
                events
                    .commit(messages[appended_from..].to_vec(), recovery_events)
                    .await?;
                *persisted_message_count = (*persisted_message_count)
                    .saturating_add(messages.len().saturating_sub(appended_from));
                if cancelled {
                    return Ok(run_result(
                        AgentRunStatus::Cancelled,
                        messages,
                        steps,
                        usage,
                        cost_microunits,
                        output_resource,
                    ));
                }
            }
        }
    } else if resuming_existing_turn
        && let Some(receipt) = tool_execution_resume_receipt(&messages)?
        && request.turn_id.as_deref() == Some(receipt.turn_id.as_str())
    {
        first_model_step = receipt.continuation.next_step_index;
        max_steps = receipt.continuation.max_steps;
        budget = receipt.continuation.budget;
        usage = receipt.continuation.usage;
        usage.add(&preparation_usage);
        cost_microunits = receipt
            .continuation
            .cost_microunits
            .saturating_add(preparation_cost_microunits);
        output_resource = receipt.continuation.output_resource;
    } else if let Some(receipt) = interaction_resume_receipt(&messages)?
        && receipt.resolutions == request.interaction_resolutions
    {
        first_model_step = receipt.continuation.next_step_index;
        max_steps = receipt.continuation.max_steps;
        budget = receipt.continuation.budget;
        usage = receipt.continuation.usage;
        usage.add(&preparation_usage);
        cost_microunits = receipt
            .continuation
            .cost_microunits
            .saturating_add(preparation_cost_microunits);
        output_resource = receipt.continuation.output_resource;
    } else if let Some(pending) = pending_tool_batch(&messages)? {
        let continuation = pending
            .continuation
            .unwrap_or_else(|| PendingRunContinuation {
                next_step_index: 1,
                max_steps: request.max_steps,
                budget: request.budget.clone(),
                usage: AgentUsage::default(),
                cost_microunits: 0,
                output_resource: None,
            });
        first_model_step = continuation.next_step_index;
        max_steps = continuation.max_steps;
        budget = continuation.budget.clone();
        usage = continuation.usage.clone();
        usage.add(&preparation_usage);
        cost_microunits = continuation
            .cost_microunits
            .saturating_add(preparation_cost_microunits);
        output_resource = continuation.output_resource.clone();
        let action_step_index = first_model_step.saturating_sub(1);
        if !pending.interactions.is_empty() {
            match resolve_interactions(&pending.interactions, &request.interaction_resolutions)? {
                InteractionResolutionState::Waiting => {
                    return Ok(waiting_interaction_result(
                        messages,
                        steps,
                        usage,
                        cost_microunits,
                        output_resource,
                        pending.interactions,
                    ));
                }
                InteractionResolutionState::Ready {
                    resolutions,
                    cancelled,
                } => {
                    let appended_from = messages.len();
                    append_interaction_results(
                        &mut messages,
                        &pending.tool_calls,
                        &resolutions,
                        &mut steps,
                        action_step_index,
                    )?;
                    attach_interaction_resume_receipt(
                        &mut messages,
                        &InteractionResumeReceipt {
                            resolutions: resolutions.clone(),
                            continuation: continuation.clone(),
                        },
                    )?;
                    let turn_id = events.turn_id().to_string();
                    events
                        .commit(
                            messages[appended_from..].to_vec(),
                            interaction_resolution_events(&turn_id, &resolutions),
                        )
                        .await?;
                    *persisted_message_count = (*persisted_message_count)
                        .saturating_add(messages.len().saturating_sub(appended_from));
                    if cancelled {
                        return Ok(run_result(
                            AgentRunStatus::Cancelled,
                            messages,
                            steps,
                            usage,
                            cost_microunits,
                            output_resource,
                        ));
                    }
                }
            }
        } else {
            match resolve_approvals(
                &pending.approvals,
                &request.permission_decisions,
                request.permission_mode,
                approval_denial_policy,
            )? {
                ApprovalResolution::Waiting => {
                    return Ok(waiting_approval_result(
                        messages,
                        steps,
                        usage,
                        cost_microunits,
                        output_resource,
                        pending.approvals,
                    ));
                }
                ApprovalResolution::Stopped(status) => {
                    return Ok(run_result(
                        status,
                        messages,
                        steps,
                        usage,
                        cost_microunits,
                        output_resource,
                    ));
                }
                ApprovalResolution::Ready { approvals, blocked } => {
                    queue_full_mode_approvals(events, request.permission_mode, &approvals);
                    if let Some(pending) = execute_tool_batch_recoverably(
                        ctx,
                        request,
                        RecoverableToolBatch {
                            tool_calls: pending.tool_calls,
                            approvals,
                            blocked,
                            step_index: action_step_index,
                        },
                        &mut messages,
                        &mut steps,
                        events,
                        persisted_message_count,
                        &continuation,
                    )
                    .await?
                    {
                        return Ok(waiting_interaction_result(
                            messages,
                            steps,
                            usage,
                            cost_microunits,
                            output_resource,
                            pending,
                        ));
                    }
                }
            }
        }
    }

    if first_model_step >= max_steps {
        return Ok(run_result(
            AgentRunStatus::BudgetExceeded,
            messages,
            steps,
            usage,
            cost_microunits,
            output_resource,
        ));
    }

    for step_index in first_model_step..max_steps {
        if model_synced_message_count < messages.len() {
            let current_version = request
                .session_id
                .as_ref()
                .map(|_| SessionVersion(events.current_sequence()));
            let rebuilt = rebuild_model_context(
                ctx,
                request,
                events.turn_id(),
                compaction.clone(),
                &messages,
                profile.as_ref(),
                current_version,
            )
            .await?;
            model_messages = rebuilt.messages;
            usage.add(&rebuilt.usage);
            cost_microunits = cost_microunits.saturating_add(rebuilt.cost_microunits);
            if exceeds_budget(&budget, &usage, cost_microunits) {
                return Ok(run_result(
                    AgentRunStatus::BudgetExceeded,
                    messages,
                    steps,
                    usage,
                    cost_microunits,
                    output_resource,
                ));
            }
        }
        events
            .emit(
                AgentEvent::StepState {
                    turn_id: events.turn_id().to_string(),
                    step_index,
                    status: "model_started".into(),
                },
                "model step started",
            )
            .await?;
        let tool_list_outcome = ctx
            .call::<AgentToolListProtocol>(AgentToolListRequest {
                profile_id: Some(request.profile_id.clone()),
            })
            .await
            .map_err(runtime_agent_error)?;
        let listed_tools: AgentToolListResult =
            completed_output(PLUGIN_ID, ctx.task_id(), tool_list_outcome)
                .map_err(runtime_agent_error)?;
        let model_request = build_model_generate_request(
            &model,
            &model_messages,
            &budget,
            &usage,
            request,
            profile.as_ref(),
            events.turn_id(),
            listed_tools.tools,
        );
        let generated = if request.stream {
            let outcome = ctx
                .call::<AgentModelStreamProtocol>(AgentModelStreamRequest {
                    request: model_request,
                })
                .await
                .map_err(runtime_agent_error)?;
            let streamed: AgentModelStreamResult =
                completed_output(PLUGIN_ID, ctx.task_id(), outcome).map_err(runtime_agent_error)?;
            steps.push(AgentStepRecord {
                step_index,
                kind: "model_stream".into(),
                detail: Some(serde_json::json!({"stream": streamed.stream.clone()})),
            });
            AgentModelGenerateResult {
                message: streamed.message,
                reasoning: streamed.reasoning,
                stop_reason: streamed.stop_reason,
                tool_calls: streamed.tool_calls,
                usage: streamed.usage,
                cost_microunits: streamed.cost_microunits,
                raw: None,
                output_resource: Some(streamed.stream),
            }
        } else {
            let outcome = ctx
                .call::<AgentModelGenerateProtocol>(model_request)
                .await
                .map_err(runtime_agent_error)?;
            let generated: AgentModelGenerateResult =
                completed_output(PLUGIN_ID, ctx.task_id(), outcome).map_err(runtime_agent_error)?;
            steps.push(AgentStepRecord {
                step_index,
                kind: "model_generate".into(),
                detail: Some(serde_json::json!({
                    "model": model,
                    "stop_reason": generated.stop_reason,
                })),
            });
            generated
        };
        if let Some(reasoning) = generated.reasoning.as_deref()
            && !reasoning.is_empty()
        {
            events
                .emit(
                    AgentEvent::ReasoningDelta {
                        turn_id: events.turn_id().to_string(),
                        text: reasoning.to_owned(),
                    },
                    "model reasoning recorded",
                )
                .await?;
        }
        events
            .emit(
                AgentEvent::StepState {
                    turn_id: events.turn_id().to_string(),
                    step_index,
                    status: "model_completed".into(),
                },
                "model step completed",
            )
            .await?;

        usage.add(&generated.usage);
        cost_microunits = cost_microunits.saturating_add(generated.cost_microunits);
        output_resource = generated.output_resource.clone().or(output_resource);
        let mut assistant = generated.message;
        let mut meta = match assistant.metadata.take() {
            Some(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        if let Some(reasoning) = generated.reasoning.as_deref()
            && !reasoning.is_empty()
        {
            meta.entry("reasoning_content")
                .or_insert_with(|| serde_json::Value::String(reasoning.to_owned()));
        }
        if !generated.tool_calls.is_empty() {
            meta.insert("tool_calls".into(), serde_json::json!(generated.tool_calls));
        }
        if !meta.is_empty() {
            assistant.metadata = Some(serde_json::Value::Object(meta));
        }
        model_messages.push(assistant.clone());
        messages.push(assistant);
        model_synced_message_count = messages.len();

        if exceeds_budget(&budget, &usage, cost_microunits)
            || generated.stop_reason == AgentModelStopReason::Length
        {
            return Ok(run_result(
                AgentRunStatus::BudgetExceeded,
                messages,
                steps,
                usage,
                cost_microunits,
                output_resource,
            ));
        }
        if generated.stop_reason == AgentModelStopReason::ContentFilter {
            return Err(AgentError::new(
                "agent.model.content_filtered",
                "model stopped because content was filtered",
            ));
        }
        if generated.tool_calls.is_empty() {
            if generated.stop_reason == AgentModelStopReason::ToolCalls {
                return Err(AgentError::new(
                    "agent.model.invalid_result",
                    "model declared tool_calls without returning a tool call",
                ));
            }
            return Ok(run_result(
                AgentRunStatus::Completed,
                messages,
                steps,
                usage,
                cost_microunits,
                output_resource,
            ));
        }

        if budget_exhausted_for_followup(&budget, &usage, cost_microunits) {
            return Ok(run_result(
                AgentRunStatus::BudgetExceeded,
                messages,
                steps,
                usage,
                cost_microunits,
                output_resource,
            ));
        }

        let tool_calls = generated.tool_calls;
        let current_version = effective_session_version(events.current_sequence(), messages.len());
        let pending_interactions =
            interaction_requests(ctx, request, current_version, &tool_calls).await?;
        if !pending_interactions.is_empty() {
            if pending_interactions.len() != tool_calls.len() {
                return Err(AgentError::new(
                    "agent.interaction.mixed_tool_batch",
                    "user interactions cannot be mixed with routed tool calls in one model step",
                ));
            }
            attach_pending_interactions(&mut messages, &pending_interactions)?;
            attach_run_continuation(
                &mut messages,
                &PendingRunContinuation {
                    next_step_index: step_index.saturating_add(1),
                    max_steps,
                    budget: budget.clone(),
                    usage: usage.clone(),
                    cost_microunits,
                    output_resource: output_resource.clone(),
                },
            )?;
            steps.push(AgentStepRecord {
                step_index,
                kind: "interaction_requested".into(),
                detail: Some(serde_json::json!({
                    "interactions": pending_interactions
                        .iter()
                        .map(|interaction| &interaction.interaction_id)
                        .collect::<Vec<_>>()
                })),
            });
            return Ok(waiting_interaction_result(
                messages,
                steps,
                usage,
                cost_microunits,
                output_resource,
                pending_interactions,
            ));
        }
        let plan = approval_requests(
            ctx,
            request,
            current_version,
            &tool_calls,
            &permission_policy,
            request.permission_mode,
        )
        .await?;
        match resolve_approvals(
            &plan.pending,
            &request.permission_decisions,
            request.permission_mode,
            approval_denial_policy,
        )? {
            ApprovalResolution::Waiting => {
                attach_pending_approvals(&mut messages, &plan.pending)?;
                attach_run_continuation(
                    &mut messages,
                    &PendingRunContinuation {
                        next_step_index: step_index.saturating_add(1),
                        max_steps,
                        budget: budget.clone(),
                        usage: usage.clone(),
                        cost_microunits,
                        output_resource: output_resource.clone(),
                    },
                )?;
                steps.push(AgentStepRecord {
                    step_index,
                    kind: "approval_requested".into(),
                    detail: Some(serde_json::json!({
                        "actions": plan.pending.iter().map(|request| &request.action_id).collect::<Vec<_>>()
                    })),
                });
                return Ok(waiting_approval_result(
                    messages,
                    steps,
                    usage,
                    cost_microunits,
                    output_resource,
                    plan.pending,
                ));
            }
            ApprovalResolution::Stopped(status) => {
                return Ok(run_result(
                    status,
                    messages,
                    steps,
                    usage,
                    cost_microunits,
                    output_resource,
                ));
            }
            ApprovalResolution::Ready { approvals, blocked } => {
                queue_full_mode_approvals(events, request.permission_mode, &approvals);
                let mut blocked = blocked;
                blocked.extend(plan.blocked);
                let continuation = PendingRunContinuation {
                    next_step_index: step_index.saturating_add(1),
                    max_steps,
                    budget: budget.clone(),
                    usage: usage.clone(),
                    cost_microunits,
                    output_resource: output_resource.clone(),
                };
                if let Some(pending) = execute_tool_batch_recoverably(
                    ctx,
                    request,
                    RecoverableToolBatch {
                        tool_calls,
                        approvals,
                        blocked,
                        step_index,
                    },
                    &mut messages,
                    &mut steps,
                    events,
                    persisted_message_count,
                    &continuation,
                )
                .await?
                {
                    return Ok(waiting_interaction_result(
                        messages,
                        steps,
                        usage,
                        cost_microunits,
                        output_resource,
                        pending,
                    ));
                }
            }
        }
    }

    Ok(run_result(
        AgentRunStatus::BudgetExceeded,
        messages,
        steps,
        usage,
        cost_microunits,
        output_resource,
    ))
}

struct RecoverableToolBatch {
    tool_calls: Vec<AgentToolCall>,
    approvals: std::collections::BTreeMap<String, AgentToolApproval>,
    blocked: std::collections::BTreeMap<String, AgentError>,
    step_index: u32,
}

fn effective_approval_denial_policy(
    request: &AgentRunRequest,
    profile: Option<&AgentRuntimeProfile>,
) -> ApprovalDenialPolicy {
    match request.approval_denial_policy {
        ApprovalDenialPolicy::ContinueWithToolError => ApprovalDenialPolicy::ContinueWithToolError,
        ApprovalDenialPolicy::CancelRun => profile
            .map(|profile| profile.approval_denial_policy)
            .unwrap_or_default(),
    }
}

async fn execute_tool_batch_recoverably(
    ctx: &AsyncRunnerContext,
    request: &AgentRunRequest,
    batch: RecoverableToolBatch,
    messages: &mut Vec<AgentMessage>,
    steps: &mut Vec<AgentStepRecord>,
    events: &mut RunEventPublisher<'_>,
    persisted_message_count: &mut usize,
    continuation: &PendingRunContinuation,
) -> AgentResult<Option<Vec<InteractionRequest>>> {
    let RecoverableToolBatch {
        tool_calls,
        approvals,
        blocked,
        step_index,
    } = batch;
    attach_run_continuation(messages, continuation)?;
    let blocked_calls = tool_calls
        .iter()
        .filter(|call| blocked.contains_key(&call.call_id))
        .cloned()
        .collect::<Vec<_>>();
    let executable = tool_calls
        .into_iter()
        .filter(|call| !blocked.contains_key(&call.call_id))
        .collect::<Vec<_>>();
    append_blocked_tool_results(&blocked_calls, &blocked, messages, steps, step_index)?;
    if executable.is_empty() && !blocked_calls.is_empty() {
        attach_tool_execution_resume_receipt(
            messages,
            &ToolExecutionResumeReceipt {
                turn_id: events.turn_id().to_owned(),
                call_ids: blocked_calls
                    .iter()
                    .map(|call| call.call_id.clone())
                    .collect(),
                continuation: continuation.clone(),
            },
        )?;
    }

    let mut boundary_events =
        tool_completion_events(events.turn_id(), &blocked_calls, "操作已被权限策略阻止");
    boundary_events.extend(tool_start_events(events.turn_id(), &executable));
    events
        .commit(
            messages[*persisted_message_count..].to_vec(),
            boundary_events,
        )
        .await?;
    *persisted_message_count = messages.len();
    if executable.is_empty() {
        return Ok(None);
    }

    let appended_from = messages.len();
    let steps_from = steps.len();
    if let Err(_error) = execute_tool_batch(
        ctx,
        request,
        executable.clone(),
        approvals,
        std::collections::BTreeMap::new(),
        messages,
        steps,
        step_index,
    )
    .await
    {
        messages.truncate(appended_from);
        steps.truncate(steps_from);
        let recovery_version = effective_session_version(events.current_sequence(), messages.len());
        return tool_recovery_interactions(request, recovery_version, &executable).map(Some);
    }
    attach_tool_execution_resume_receipt(
        messages,
        &ToolExecutionResumeReceipt {
            turn_id: events.turn_id().to_owned(),
            call_ids: executable.iter().map(|call| call.call_id.clone()).collect(),
            continuation: continuation.clone(),
        },
    )?;
    events
        .commit(
            messages[appended_from..].to_vec(),
            tool_completion_events(events.turn_id(), &executable, "操作已完成"),
        )
        .await?;
    *persisted_message_count = messages.len();
    Ok(None)
}

fn append_blocked_tool_results(
    tool_calls: &[AgentToolCall],
    blocked_errors: &std::collections::BTreeMap<String, AgentError>,
    messages: &mut Vec<AgentMessage>,
    steps: &mut Vec<AgentStepRecord>,
    step_index: u32,
) -> AgentResult<()> {
    for tool_call in tool_calls {
        let error = blocked_errors
            .get(&tool_call.call_id)
            .cloned()
            .unwrap_or_else(|| {
                AgentError::new(
                    "agent.permission.read_only",
                    format!("tool `{}` is blocked by read-only policy", tool_call.name),
                )
            });
        messages.push(AgentMessage {
            role: AgentRole::Tool,
            content: serde_json::to_string(&error)
                .map_err(|error| AgentError::invalid_input(error.to_string()))?,
            name: Some(tool_call.name.clone()),
            metadata: Some(
                serde_json::to_value(AgentToolResultMetadata {
                    call_id: tool_call.call_id.clone(),
                    output_ref: None,
                    is_error: true,
                    error: Some(error.clone()),
                })
                .map_err(|error| AgentError::invalid_input(error.to_string()))?,
            ),
            parts: Vec::new(),
        });
        steps.push(AgentStepRecord {
            step_index,
            kind: "tool_blocked".into(),
            detail: Some(serde_json::json!({
                "call_id": tool_call.call_id,
                "name": tool_call.name,
                "is_error": true,
                "error_code": error.code,
            })),
        });
    }
    Ok(())
}

fn tool_start_events(turn_id: &str, tool_calls: &[AgentToolCall]) -> Vec<(AgentEvent, String)> {
    tool_calls
        .iter()
        .map(|call| {
            (
                AgentEvent::ToolCallStarted {
                    turn_id: turn_id.to_owned(),
                    call_id: call.call_id.clone(),
                    name: call.name.clone(),
                    input: call.input.clone(),
                },
                "tool call started".to_owned(),
            )
        })
        .collect()
}

pub(crate) fn interaction_resolution_events(
    turn_id: &str,
    resolutions: &[InteractionResolution],
) -> Vec<(AgentEvent, String)> {
    resolutions
        .iter()
        .cloned()
        .map(|resolution| {
            (
                AgentEvent::InteractionResolved {
                    turn_id: turn_id.to_owned(),
                    resolution,
                },
                "interaction resolved".to_owned(),
            )
        })
        .collect()
}

fn tool_completion_events(
    turn_id: &str,
    tool_calls: &[AgentToolCall],
    summary: &str,
) -> Vec<(AgentEvent, String)> {
    tool_calls
        .iter()
        .map(|call| {
            (
                AgentEvent::ToolCallCompleted {
                    turn_id: turn_id.to_owned(),
                    call_id: call.call_id.clone(),
                    summary: call.name.clone(),
                    details: None,
                },
                summary.to_owned(),
            )
        })
        .collect()
}

async fn execute_tool_batch(
    ctx: &AsyncRunnerContext,
    request: &AgentRunRequest,
    tool_calls: Vec<AgentToolCall>,
    mut approvals: std::collections::BTreeMap<String, AgentToolApproval>,
    blocked: std::collections::BTreeMap<String, AgentError>,
    messages: &mut Vec<AgentMessage>,
    steps: &mut Vec<AgentStepRecord>,
    step_index: u32,
) -> AgentResult<()> {
    let executable = tool_calls
        .iter()
        .filter(|tool_call| !blocked.contains_key(&tool_call.call_id))
        .cloned()
        .collect::<Vec<_>>();
    let outcomes = ctx
        .call_batch::<AgentToolExecuteProtocol, _>(executable.iter().map(|tool_call| {
            AgentToolExecuteRequest {
                call_id: Some(tool_call.call_id.clone()),
                name: tool_call.name.clone(),
                input: tool_call.input.clone(),
                session_id: request.session_id.clone(),
                approval: approvals.remove(&tool_call.call_id),
                context: request.metadata.clone(),
                permission_mode: request.permission_mode,
            }
        }))
        .await
        .map_err(runtime_agent_error)?;
    let mut completed = executable
        .into_iter()
        .zip(outcomes)
        .map(|(tool_call, outcome)| {
            let result: AgentToolExecuteResult =
                completed_output(PLUGIN_ID, ctx.task_id(), outcome).map_err(runtime_agent_error)?;
            Ok((tool_call.call_id, result))
        })
        .collect::<AgentResult<std::collections::BTreeMap<_, _>>>()?;
    for tool_call in tool_calls {
        let tool_result = if let Some(error) = blocked.get(&tool_call.call_id) {
            AgentToolExecuteResult {
                call_id: Some(tool_call.call_id.clone()),
                name: tool_call.name.clone(),
                output: None,
                output_ref: None,
                error: Some(error.clone()),
                approved: false,
            }
        } else {
            completed.remove(&tool_call.call_id).ok_or_else(|| {
                AgentError::new(
                    "agent.tool.result_missing",
                    "tool batch result does not match the requested call",
                )
            })?
        };
        if tool_result.call_id.as_deref() != Some(tool_call.call_id.as_str()) {
            return Err(AgentError::new(
                "agent.tool.invalid_result",
                "tool result call_id does not match the requested tool call",
            ));
        }
        if tool_result.error.is_some()
            && (tool_result.output.is_some() || tool_result.output_ref.is_some())
        {
            return Err(AgentError::new(
                "agent.tool.invalid_result",
                "tool result cannot contain both output and error",
            ));
        }
        if tool_result.error.is_none()
            && tool_result.output.is_none()
            && tool_result.output_ref.is_none()
        {
            return Err(AgentError::new(
                "agent.tool.invalid_result",
                "tool result must contain output, output_ref or error",
            ));
        }
        let content = if let Some(error) = &tool_result.error {
            serde_json::to_string(error)
                .map_err(|error| AgentError::invalid_input(error.to_string()))?
        } else if let Some(output) = &tool_result.output {
            output.to_string()
        } else {
            serde_json::json!({"output_ref": tool_result.output_ref}).to_string()
        };
        let metadata = AgentToolResultMetadata {
            call_id: tool_call.call_id.clone(),
            output_ref: tool_result.output_ref.clone(),
            is_error: tool_result.error.is_some(),
            error: tool_result.error.clone(),
        };
        messages.push(AgentMessage {
            role: AgentRole::Tool,
            content,
            name: Some(tool_result.name.clone()),
            metadata: Some(
                serde_json::to_value(metadata)
                    .map_err(|error| AgentError::invalid_input(error.to_string()))?,
            ),
            parts: Vec::new(),
        });
        steps.push(AgentStepRecord {
            step_index,
            kind: if blocked.contains_key(&tool_call.call_id) {
                "tool_blocked".into()
            } else {
                "tool_execute".into()
            },
            detail: Some(serde_json::json!({
                "call_id": tool_call.call_id,
                "name": tool_result.name,
                "is_error": tool_result.error.is_some(),
            })),
        });
    }
    Ok(())
}

fn waiting_approval_result(
    messages: Vec<AgentMessage>,
    steps: Vec<AgentStepRecord>,
    usage: AgentUsage,
    cost_microunits: u64,
    output_resource: Option<ResourceRef>,
    pending_approvals: Vec<PermissionRequest>,
) -> AgentRunResult {
    let mut result = run_result(
        AgentRunStatus::WaitingApproval,
        messages,
        steps,
        usage,
        cost_microunits,
        output_resource,
    );
    result.pending_approvals = pending_approvals;
    result
}

fn waiting_interaction_result(
    messages: Vec<AgentMessage>,
    steps: Vec<AgentStepRecord>,
    usage: AgentUsage,
    cost_microunits: u64,
    output_resource: Option<ResourceRef>,
    pending_interactions: Vec<InteractionRequest>,
) -> AgentRunResult {
    let mut result = run_result(
        AgentRunStatus::WaitingInteraction,
        messages,
        steps,
        usage,
        cost_microunits,
        output_resource,
    );
    result.pending_interactions = pending_interactions;
    result
}

fn budget_exhausted_for_followup(
    budget: &AgentRunBudget,
    usage: &AgentUsage,
    cost_microunits: u64,
) -> bool {
    budget
        .max_total_tokens
        .is_some_and(|limit| usage.total_tokens >= limit)
        || budget
            .max_cost_microunits
            .is_some_and(|limit| cost_microunits >= limit)
}

fn exceeds_budget(budget: &AgentRunBudget, usage: &AgentUsage, cost_microunits: u64) -> bool {
    budget
        .max_total_tokens
        .is_some_and(|limit| usage.total_tokens > limit)
        || budget
            .max_cost_microunits
            .is_some_and(|limit| cost_microunits > limit)
}

fn run_result(
    status: AgentRunStatus,
    messages: Vec<AgentMessage>,
    steps: Vec<AgentStepRecord>,
    usage: AgentUsage,
    cost_microunits: u64,
    output_resource: Option<ResourceRef>,
) -> AgentRunResult {
    AgentRunResult {
        status,
        messages,
        steps,
        usage,
        cost_microunits,
        output_resource,
        pending_approvals: Vec::new(),
        pending_interactions: Vec::new(),
        events: Vec::new(),
    }
}
