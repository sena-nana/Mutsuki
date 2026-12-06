use mutsuki_agent_contracts::*;
use mutsuki_agent_sdk::{AgentToolListProtocol, completed_output};
use mutsuki_runtime_sdk::AsyncRunnerContext;

use crate::context_bridge::{RunEventPublisher, runtime_agent_error};
use crate::plugin::PLUGIN_ID;

pub(crate) enum ApprovalResolution {
    Waiting,
    Stopped(AgentRunStatus),
    Ready {
        approvals: std::collections::BTreeMap<String, AgentToolApproval>,
        blocked: std::collections::BTreeMap<String, AgentError>,
    },
}

pub(crate) struct PermissionPlan {
    pub(crate) pending: Vec<PermissionRequest>,
    pub(crate) blocked: std::collections::BTreeMap<String, AgentError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolPermissionGate {
    Allow,
    RequireApproval,
    BlockReadOnly,
    DenyPermission,
}

pub(crate) async fn approval_requests(
    ctx: &AsyncRunnerContext,
    request: &AgentRunRequest,
    session_version: u64,
    tool_calls: &[AgentToolCall],
    policy: &AgentPermissionPolicy,
    permission_mode: AgentPermissionMode,
) -> AgentResult<PermissionPlan> {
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
    let mut blocked = std::collections::BTreeMap::new();
    for call in tool_calls {
        let descriptor = descriptors
            .get(&call.name)
            .ok_or_else(|| AgentError::not_found(format!("tool `{}` not registered", call.name)))?;
        match classify_tool_permission(descriptor, policy, permission_mode) {
            ToolPermissionGate::Allow => {}
            ToolPermissionGate::BlockReadOnly => {
                blocked.insert(
                    call.call_id.clone(),
                    AgentError::new(
                        "agent.permission.read_only",
                        format!("tool `{}` is blocked by read-only policy", call.name),
                    ),
                );
            }
            ToolPermissionGate::DenyPermission => {
                blocked.insert(
                    call.call_id.clone(),
                    AgentError::new(
                        "agent.permission.denied",
                        format!("tool `{}` is denied by permission policy", call.name),
                    ),
                );
            }
            ToolPermissionGate::RequireApproval => {
                let session_id = session_id.ok_or_else(|| {
                    AgentError::new(
                        "agent.approval.session_required",
                        "approval-bound tools require a durable session",
                    )
                })?;
                pending.push(PermissionRequest {
                    session_id: session_id.into(),
                    turn_id: request
                        .turn_id
                        .clone()
                        .unwrap_or_else(|| format!("turn:{session_id}:{session_version}")),
                    action_id: call.call_id.clone(),
                    tool: call.name.clone(),
                    side_effect: descriptor.side_effect,
                    summary: format!("Allow `{}` for this coding action", descriptor.name),
                    version: session_version,
                });
            }
        }
    }
    Ok(PermissionPlan { pending, blocked })
}

pub(crate) fn classify_tool_permission(
    descriptor: &AgentToolDescriptor,
    policy: &AgentPermissionPolicy,
    mode: AgentPermissionMode,
) -> ToolPermissionGate {
    if !policy.allowed_permissions.is_empty()
        && !descriptor.permissions.is_empty()
        && !descriptor
            .permissions
            .iter()
            .any(|permission| policy.allowed_permissions.contains(permission))
    {
        return ToolPermissionGate::DenyPermission;
    }
    if mode == AgentPermissionMode::ReadOnly && descriptor.side_effect.is_write() {
        return ToolPermissionGate::BlockReadOnly;
    }
    let policy_requires_approval = policy.require_approval.contains(&descriptor.side_effect)
        && !policy.auto_allow.contains(&descriptor.side_effect);
    if descriptor.requires_approval || policy_requires_approval {
        ToolPermissionGate::RequireApproval
    } else {
        ToolPermissionGate::Allow
    }
}

pub(crate) fn queue_full_mode_approvals(
    events: &mut RunEventPublisher<'_>,
    permission_mode: AgentPermissionMode,
    approvals: &std::collections::BTreeMap<String, AgentToolApproval>,
) {
    if permission_mode != AgentPermissionMode::Full {
        return;
    }
    for approval in approvals.values() {
        events.queue(
            AgentEvent::ApprovalRequest {
                request: approval.request.clone(),
            },
            "approval requested",
        );
    }
}

pub(crate) fn resolve_approvals(
    pending: &[PermissionRequest],
    decisions: &[PermissionDecision],
    permission_mode: AgentPermissionMode,
    approval_denial_policy: ApprovalDenialPolicy,
) -> AgentResult<ApprovalResolution> {
    let mut approvals = std::collections::BTreeMap::new();
    let mut blocked = std::collections::BTreeMap::new();
    for request in pending {
        let exact = decisions.iter().find(|decision| {
            decision.session_id == request.session_id
                && decision.turn_id == request.turn_id
                && decision.action_id == request.action_id
                && decision.version == request.version
        });
        let synthesized;
        let decision = if let Some(decision) = exact {
            decision
        } else if permission_mode == AgentPermissionMode::Full
            && !permission_request_is_high_risk(request)
        {
            // Full still auto-approves routine workspace tools, but never
            // high-risk process/shell/http/browser/network (or External* I/O).
            synthesized = PermissionDecision {
                session_id: request.session_id.clone(),
                turn_id: request.turn_id.clone(),
                action_id: request.action_id.clone(),
                version: request.version,
                decision: PermissionDecisionKind::Approved,
            };
            &synthesized
        } else if permission_mode == AgentPermissionMode::ReadOnly
            && readonly_side_effect(&request.side_effect)
        {
            synthesized = PermissionDecision {
                session_id: request.session_id.clone(),
                turn_id: request.turn_id.clone(),
                action_id: request.action_id.clone(),
                version: request.version,
                decision: PermissionDecisionKind::Approved,
            };
            &synthesized
        } else if permission_mode == AgentPermissionMode::ReadOnly {
            blocked.insert(
                request.action_id.clone(),
                AgentError::new(
                    "agent.permission.read_only",
                    format!("tool `{}` is blocked by read-only policy", request.tool),
                ),
            );
            continue;
        } else {
            // Ask mode, or Full + high-risk tool without an explicit decision.
            if decisions
                .iter()
                .any(|decision| decision.action_id == request.action_id)
            {
                return Err(AgentError::new(
                    "agent.approval.stale",
                    "approval decision does not match the pending session, turn or version",
                ));
            }
            return Ok(ApprovalResolution::Waiting);
        };
        match decision.decision {
            PermissionDecisionKind::Approved => {
                approvals.insert(
                    request.action_id.clone(),
                    AgentToolApproval {
                        request: request.clone(),
                        decision: decision.clone(),
                    },
                );
            }
            PermissionDecisionKind::Rejected => match approval_denial_policy {
                ApprovalDenialPolicy::CancelRun => {
                    return Ok(ApprovalResolution::Stopped(AgentRunStatus::Cancelled));
                }
                ApprovalDenialPolicy::ContinueWithToolError => {
                    blocked.insert(
                        request.action_id.clone(),
                        AgentError::new(
                            "agent.approval.denied",
                            format!("tool execution denied by user for `{}`", request.tool),
                        ),
                    );
                }
            },
            PermissionDecisionKind::Cancelled => {
                return Ok(ApprovalResolution::Stopped(AgentRunStatus::Cancelled));
            }
            PermissionDecisionKind::TimedOut => {
                return Ok(ApprovalResolution::Stopped(AgentRunStatus::Failed));
            }
        }
    }
    Ok(ApprovalResolution::Ready { approvals, blocked })
}

/// High-risk tool classes that must not be auto-approved under Full mode.
/// Kept in sync with Lilia `permission-modes.json` `highRiskToolClasses`
/// (`process`, `network`, `http`, `browser`, `shell`).
fn permission_request_is_high_risk(request: &PermissionRequest) -> bool {
    if matches!(
        request.side_effect,
        ToolSideEffect::ExternalWrite | ToolSideEffect::ExternalRead
    ) {
        return true;
    }
    tool_name_is_high_risk_class(&request.tool)
}

fn tool_name_is_high_risk_class(tool: &str) -> bool {
    let normalized = tool.to_ascii_lowercase();
    if normalized == "computer.shell.exec" || normalized == "computer.browser.snapshot" {
        return true;
    }
    normalized
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| matches!(part, "process" | "shell" | "http" | "browser" | "network"))
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn readonly_side_effect(side_effect: &ToolSideEffect) -> bool {
    matches!(
        side_effect,
        ToolSideEffect::None | ToolSideEffect::WorkspaceRead | ToolSideEffect::ExternalRead
    )
}

pub(crate) fn attach_pending_approvals(
    messages: &mut [AgentMessage],
    pending: &[PermissionRequest],
) -> AgentResult<()> {
    let message = messages
        .last_mut()
        .filter(|message| message.role == AgentRole::Assistant)
        .ok_or_else(|| AgentError::invalid_input("approval requires an assistant tool call"))?;
    let metadata = message
        .metadata
        .get_or_insert_with(|| serde_json::json!({}));
    let object = metadata
        .as_object_mut()
        .ok_or_else(|| AgentError::invalid_input("assistant metadata must be an object"))?;
    object.insert(
        "pending_approvals".into(),
        serde_json::to_value(pending)
            .map_err(|error| AgentError::invalid_input(error.to_string()))?,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_permission_is_a_user_cancellation_while_timeout_is_a_failure() {
        let pending = PermissionRequest {
            session_id: "session".into(),
            turn_id: "turn".into(),
            action_id: "write-1".into(),
            tool: "workspace.write".into(),
            side_effect: ToolSideEffect::WorkspaceWrite,
            summary: "Allow write".into(),
            version: 2,
        };
        let decision = |decision| PermissionDecision {
            session_id: pending.session_id.clone(),
            turn_id: pending.turn_id.clone(),
            action_id: pending.action_id.clone(),
            version: pending.version,
            decision,
        };

        assert!(matches!(
            resolve_approvals(
                std::slice::from_ref(&pending),
                &[decision(PermissionDecisionKind::Rejected)],
                AgentPermissionMode::Ask,
                ApprovalDenialPolicy::CancelRun,
            )
            .unwrap(),
            ApprovalResolution::Stopped(AgentRunStatus::Cancelled)
        ));
        assert!(matches!(
            resolve_approvals(
                std::slice::from_ref(&pending),
                &[decision(PermissionDecisionKind::TimedOut)],
                AgentPermissionMode::Ask,
                ApprovalDenialPolicy::CancelRun,
            )
            .unwrap(),
            ApprovalResolution::Stopped(AgentRunStatus::Failed)
        ));
    }

    #[test]
    fn rejected_permission_with_continue_policy_returns_blocked_tool_error() {
        let pending = PermissionRequest {
            session_id: "session".into(),
            turn_id: "turn".into(),
            action_id: "write-1".into(),
            tool: "workspace.write".into(),
            side_effect: ToolSideEffect::WorkspaceWrite,
            summary: "Allow write".into(),
            version: 2,
        };
        let decision = |decision| PermissionDecision {
            session_id: pending.session_id.clone(),
            turn_id: pending.turn_id.clone(),
            action_id: pending.action_id.clone(),
            version: pending.version,
            decision,
        };

        let resolved = resolve_approvals(
            std::slice::from_ref(&pending),
            &[decision(PermissionDecisionKind::Rejected)],
            AgentPermissionMode::Ask,
            ApprovalDenialPolicy::ContinueWithToolError,
        )
        .unwrap();
        match resolved {
            ApprovalResolution::Ready { approvals, blocked } => {
                assert!(approvals.is_empty());
                let err = blocked.get("write-1").expect("rejected call is blocked");
                assert_eq!(err.code, "agent.approval.denied");
                assert!(err.message.contains("tool execution denied by user"));
            }
            _ => panic!("expected Ready with blocked tool error"),
        }

        // Explicit cancellation still aborts the run even under ContinueWithToolError.
        assert!(matches!(
            resolve_approvals(
                std::slice::from_ref(&pending),
                &[decision(PermissionDecisionKind::Cancelled)],
                AgentPermissionMode::Ask,
                ApprovalDenialPolicy::ContinueWithToolError,
            )
            .unwrap(),
            ApprovalResolution::Stopped(AgentRunStatus::Cancelled)
        ));
    }

    #[test]
    fn full_mode_auto_approves_workspace_write_but_waits_on_high_risk_shell() {
        let workspace_write = PermissionRequest {
            session_id: "session".into(),
            turn_id: "turn".into(),
            action_id: "write-1".into(),
            tool: "computer.fs.write".into(),
            side_effect: ToolSideEffect::WorkspaceWrite,
            summary: "Allow write".into(),
            version: 2,
        };
        let shell = PermissionRequest {
            session_id: "session".into(),
            turn_id: "turn".into(),
            action_id: "shell-1".into(),
            tool: "computer.shell.exec".into(),
            side_effect: ToolSideEffect::ExternalWrite,
            summary: "Allow shell".into(),
            version: 2,
        };
        let browser = PermissionRequest {
            session_id: "session".into(),
            turn_id: "turn".into(),
            action_id: "browser-1".into(),
            tool: "computer.browser.snapshot".into(),
            side_effect: ToolSideEffect::ExternalRead,
            summary: "Allow browser".into(),
            version: 2,
        };

        let ready = resolve_approvals(
            std::slice::from_ref(&workspace_write),
            &[],
            AgentPermissionMode::Full,
            ApprovalDenialPolicy::CancelRun,
        )
        .unwrap();
        assert!(
            matches!(ready, ApprovalResolution::Ready { .. }),
            "Full should still auto-approve routine workspace writes"
        );

        assert!(
            matches!(
                resolve_approvals(
                    std::slice::from_ref(&shell),
                    &[],
                    AgentPermissionMode::Full,
                    ApprovalDenialPolicy::CancelRun,
                )
                .unwrap(),
                ApprovalResolution::Waiting
            ),
            "Full must not auto-approve shell/process tools"
        );
        assert!(
            matches!(
                resolve_approvals(
                    std::slice::from_ref(&browser),
                    &[],
                    AgentPermissionMode::Full,
                    ApprovalDenialPolicy::CancelRun,
                )
                .unwrap(),
                ApprovalResolution::Waiting
            ),
            "Full must not auto-approve browser/http tools"
        );
        assert!(permission_request_is_high_risk(&shell));
        assert!(permission_request_is_high_risk(&browser));
        assert!(!permission_request_is_high_risk(&workspace_write));
        assert!(tool_name_is_high_risk_class("host.process.exec"));
        assert!(tool_name_is_high_risk_class("tool.network.fetch"));
        assert!(!tool_name_is_high_risk_class("computer.fs.read"));
    }

    #[test]
    fn read_only_blocks_write_tools_that_do_not_require_approval() {
        let mut descriptor = AgentToolDescriptor::new("workspace.write", "test.write@1", "write");
        descriptor.side_effect = ToolSideEffect::WorkspaceWrite;
        descriptor.requires_approval = false;
        assert_eq!(
            classify_tool_permission(
                &descriptor,
                &AgentPermissionPolicy::default(),
                AgentPermissionMode::ReadOnly,
            ),
            ToolPermissionGate::BlockReadOnly
        );
        descriptor.side_effect = ToolSideEffect::WorkspaceRead;
        assert_eq!(
            classify_tool_permission(
                &descriptor,
                &AgentPermissionPolicy::default(),
                AgentPermissionMode::ReadOnly,
            ),
            ToolPermissionGate::Allow
        );
    }

    #[test]
    fn permission_policy_require_approval_gates_writes_without_descriptor_flag() {
        let mut descriptor = AgentToolDescriptor::new("workspace.write", "test.write@1", "write");
        descriptor.side_effect = ToolSideEffect::WorkspaceWrite;
        let policy = AgentPermissionPolicy {
            auto_allow: vec![ToolSideEffect::None, ToolSideEffect::WorkspaceRead],
            require_approval: vec![ToolSideEffect::WorkspaceWrite],
            allowed_permissions: Vec::new(),
        };
        assert_eq!(
            classify_tool_permission(&descriptor, &policy, AgentPermissionMode::Ask),
            ToolPermissionGate::RequireApproval
        );
        descriptor.permissions = vec!["network".into()];
        let mut restricted = policy;
        restricted.allowed_permissions = vec!["workspace.write".into()];
        assert_eq!(
            classify_tool_permission(&descriptor, &restricted, AgentPermissionMode::Ask),
            ToolPermissionGate::DenyPermission
        );
    }
}
