use mutsuki_agent_contracts::*;
use mutsuki_agent_sdk::{AgentToolListProtocol, completed_output};
use mutsuki_runtime_sdk::AsyncRunnerContext;

use crate::context_bridge::runtime_agent_error;
use crate::plugin::PLUGIN_ID;

#[derive(Debug)]
pub(crate) enum InteractionResolutionState {
    Waiting,
    Ready {
        resolutions: Vec<InteractionResolution>,
        cancelled: bool,
    },
}

pub(crate) async fn interaction_requests(
    ctx: &AsyncRunnerContext,
    request: &AgentRunRequest,
    session_version: u64,
    tool_calls: &[AgentToolCall],
) -> AgentResult<Vec<InteractionRequest>> {
    let outcome = ctx
        .call::<AgentToolListProtocol>(AgentToolListRequest {
            profile_id: Some(request.profile_id.clone()),
        })
        .await
        .map_err(runtime_agent_error)?;
    let listed: AgentToolListResult =
        completed_output(PLUGIN_ID, ctx.task_id(), outcome).map_err(runtime_agent_error)?;
    let descriptors = listed
        .tools
        .into_iter()
        .map(|descriptor| (descriptor.name.clone(), descriptor))
        .collect::<std::collections::BTreeMap<_, _>>();
    let session_id = request.session_id.as_deref();
    let mut pending = Vec::new();
    for call in tool_calls {
        let descriptor = descriptors
            .get(&call.name)
            .ok_or_else(|| AgentError::not_found(format!("tool `{}` not registered", call.name)))?;
        let AgentToolExecution::Interaction { interaction_kind } = &descriptor.execution else {
            continue;
        };
        let session_id = session_id.ok_or_else(|| {
            AgentError::new(
                "agent.interaction.session_required",
                "user interactions require a durable session",
            )
        })?;
        let turn_id = request
            .turn_id
            .clone()
            .unwrap_or_else(|| format!("turn:{session_id}:{session_version}"));
        pending.push(InteractionRequest {
            session_id: session_id.to_owned(),
            turn_id,
            version: session_version,
            interaction_id: call.call_id.clone(),
            kind: interaction_kind.clone(),
            source_tool: Some(call.name.clone()),
            permission_mode: request.permission_mode,
            prompt: interaction_prompt(interaction_kind, &call.input),
            options: call.input.clone(),
            context: request.metadata.clone(),
            details: None,
        });
    }
    Ok(pending)
}

fn interaction_prompt(kind: &InteractionKind, input: &serde_json::Value) -> String {
    let direct = ["prompt", "question", "title"]
        .into_iter()
        .find_map(|key| input.get(key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(prompt) = direct {
        return prompt.to_owned();
    }
    if let Some(prompt) = input
        .get("questions")
        .and_then(serde_json::Value::as_array)
        .and_then(|questions| questions.first())
        .and_then(|question| question.get("question").or_else(|| question.get("text")))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return prompt.to_owned();
    }
    if matches!(kind, InteractionKind::PlanConfirm)
        && let Some(plan) = input
            .get("plan")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        return format!("确认执行以下计划？\n\n{plan}");
    }
    match kind {
        InteractionKind::PlanConfirm => "确认执行当前计划？".into(),
        _ => "需要你的输入才能继续。".into(),
    }
}

pub(crate) fn tool_recovery_interactions(
    request: &AgentRunRequest,
    session_version: u64,
    tool_calls: &[AgentToolCall],
) -> AgentResult<Vec<InteractionRequest>> {
    let session_id = request.session_id.as_deref().ok_or_else(|| {
        AgentError::new(
            "agent.tool.recovery_session_required",
            "interrupted tool recovery requires a durable session",
        )
    })?;
    let turn_id = request.turn_id.as_deref().ok_or_else(|| {
        AgentError::new(
            "agent.tool.recovery_turn_required",
            "interrupted tool recovery requires a durable turn id",
        )
    })?;
    Ok(tool_calls
        .iter()
        .map(|call| InteractionRequest {
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
            version: session_version,
            interaction_id: call.call_id.clone(),
            kind: InteractionKind::Custom,
            source_tool: Some(call.name.clone()),
            permission_mode: request.permission_mode,
            prompt: format!(
                "上次运行在“{}”确认结果前中断。请先检查操作结果，系统不会自动重复执行。",
                call.name
            ),
            options: serde_json::json!({
                "recovery": "ambiguous_tool_execution",
                "tool": call.name,
                "choices": [
                    {
                        "label": "操作已完成",
                        "value": { "status": "completed" }
                    },
                    {
                        "label": "确认未完成，允许重新执行",
                        "value": { "status": "retry_allowed" }
                    }
                ]
            }),
            context: request.metadata.clone(),
            details: None,
        })
        .collect())
}

pub(crate) fn resolve_interactions(
    pending: &[InteractionRequest],
    decisions: &[InteractionResolution],
) -> AgentResult<InteractionResolutionState> {
    let mut seen = std::collections::BTreeSet::new();
    if decisions
        .iter()
        .any(|decision| !seen.insert(decision.interaction_id.as_str()))
    {
        return Err(AgentError::new(
            "agent.interaction.duplicate_resolution",
            "an interaction may be resolved only once per resume request",
        ));
    }
    if decisions.iter().any(|decision| {
        !pending.iter().any(|request| {
            request.session_id == decision.session_id
                && request.turn_id == decision.turn_id
                && request.version == decision.version
                && request.interaction_id == decision.interaction_id
        })
    }) {
        return Err(AgentError::new(
            "agent.interaction.stale",
            "interaction resolution does not match the pending session, turn or version",
        ));
    }
    let mut resolutions = Vec::with_capacity(pending.len());
    for request in pending {
        let Some(decision) = decisions.iter().find(|decision| {
            request.session_id == decision.session_id
                && request.turn_id == decision.turn_id
                && request.version == decision.version
                && request.interaction_id == decision.interaction_id
        }) else {
            return Ok(InteractionResolutionState::Waiting);
        };
        resolutions.push(decision.clone());
    }
    let cancelled = resolutions.iter().any(|resolution| !resolution.accepted);
    Ok(InteractionResolutionState::Ready {
        resolutions,
        cancelled,
    })
}

pub(crate) fn attach_pending_interactions(
    messages: &mut [AgentMessage],
    pending: &[InteractionRequest],
) -> AgentResult<()> {
    let message = messages
        .last_mut()
        .filter(|message| message.role == AgentRole::Assistant)
        .ok_or_else(|| AgentError::invalid_input("interaction requires an assistant tool call"))?;
    let metadata = message
        .metadata
        .get_or_insert_with(|| serde_json::json!({}));
    let object = metadata
        .as_object_mut()
        .ok_or_else(|| AgentError::invalid_input("assistant metadata must be an object"))?;
    object.insert(
        "pending_interactions".into(),
        serde_json::to_value(pending)
            .map_err(|error| AgentError::invalid_input(error.to_string()))?,
    );
    Ok(())
}

pub(crate) fn append_interaction_results(
    messages: &mut Vec<AgentMessage>,
    tool_calls: &[AgentToolCall],
    resolutions: &[InteractionResolution],
    steps: &mut Vec<AgentStepRecord>,
    step_index: u32,
) -> AgentResult<()> {
    if tool_calls.len() != resolutions.len() {
        return Err(AgentError::new(
            "agent.interaction.result_missing",
            "every pending interaction must have one matching resolution",
        ));
    }
    for call in tool_calls {
        let resolution = resolutions
            .iter()
            .find(|resolution| resolution.interaction_id == call.call_id)
            .ok_or_else(|| {
                AgentError::new(
                    "agent.interaction.result_missing",
                    "interaction resolution does not match the requested tool call",
                )
            })?;
        let error = (!resolution.accepted).then(|| {
            AgentError::new(
                "agent.interaction.cancelled",
                "the user cancelled this interaction",
            )
        });
        let content = if resolution.accepted {
            resolution.response.to_string()
        } else {
            serde_json::json!({
                "cancelled": true,
                "response": resolution.response,
            })
            .to_string()
        };
        messages.push(AgentMessage {
            role: AgentRole::Tool,
            content,
            name: Some(call.name.clone()),
            metadata: Some(
                serde_json::to_value(AgentToolResultMetadata {
                    call_id: call.call_id.clone(),
                    output_ref: None,
                    is_error: error.is_some(),
                    error,
                })
                .map_err(|error| AgentError::invalid_input(error.to_string()))?,
            ),
            parts: Vec::new(),
        });
        steps.push(AgentStepRecord {
            step_index,
            kind: if resolution.accepted {
                "interaction_resolved".into()
            } else {
                "interaction_cancelled".into()
            },
            detail: Some(serde_json::json!({
                "interaction_id": resolution.interaction_id,
                "accepted": resolution.accepted,
            })),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interaction(id: &str, version: u64) -> InteractionRequest {
        InteractionRequest {
            session_id: "session".into(),
            turn_id: "turn".into(),
            version,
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

    fn resolution(id: &str, version: u64, accepted: bool) -> InteractionResolution {
        InteractionResolution {
            session_id: "session".into(),
            turn_id: "turn".into(),
            version,
            interaction_id: id.into(),
            accepted,
            response: serde_json::json!({ "answer": "A" }),
        }
    }

    #[test]
    fn interaction_resume_requires_every_exactly_bound_resolution() {
        let pending = vec![interaction("ask-1", 3), interaction("ask-2", 3)];
        assert!(matches!(
            resolve_interactions(&pending, &[resolution("ask-1", 3, true)]).unwrap(),
            InteractionResolutionState::Waiting
        ));

        let mut stale = resolution("ask-1", 3, true);
        stale.turn_id = "other-turn".into();
        assert_eq!(
            resolve_interactions(&pending, &[stale]).unwrap_err().code,
            "agent.interaction.stale"
        );

        let resolved = resolve_interactions(
            &pending,
            &[resolution("ask-1", 3, true), resolution("ask-2", 3, false)],
        )
        .unwrap();
        let InteractionResolutionState::Ready {
            resolutions,
            cancelled,
        } = resolved
        else {
            panic!("all pending interactions should resolve");
        };
        assert_eq!(resolutions.len(), 2);
        assert!(cancelled);
    }
}
