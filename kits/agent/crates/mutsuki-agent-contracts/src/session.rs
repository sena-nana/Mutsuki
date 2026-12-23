use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    AgentBudget, AgentEvent, AgentEventEnvelope, AgentMessage, AgentUsage, ContextInjection,
    ContextProvenance, PermissionRequest, ResourceCellRef, ResourceRef, SessionVersion,
    apply_injections_to_messages,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshotRef {
    pub session_id: String,
    pub version: SessionVersion,
    pub snapshot: ResourceRef,
    #[serde(default)]
    pub base: Option<ResourceRef>,
    #[serde(default)]
    pub deltas: Vec<ResourceRef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionDelta {
    pub session_id: String,
    pub expected_version: SessionVersion,
    pub next_version: SessionVersion,
    pub delta: ResourceRef,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentSessionEvent {
    TurnStarted {
        turn_id: String,
    },
    SnapshotAdvanced {
        snapshot: Box<SessionSnapshotRef>,
    },
    ApprovalPending {
        request: PermissionRequest,
    },
    AttemptCompleted {
        attempt_id: String,
        result: Option<Box<ResourceRef>>,
    },
    TurnCompleted {
        turn_id: String,
        result: Option<Box<ResourceRef>>,
    },
    TurnCancelled {
        turn_id: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAttemptCheckpoint {
    pub attempt_id: String,
    pub turn_id: String,
    pub step_index: u32,
    pub state: String,
    #[serde(default)]
    pub committed_side_effects: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSessionCheckpoint {
    pub session_id: String,
    #[serde(default)]
    pub profile_id: String,
    pub version: SessionVersion,
    #[serde(default)]
    pub budget: AgentBudget,
    pub state: ResourceRef,
    pub snapshot: SessionSnapshotRef,
    #[serde(default)]
    pub pending_approvals: Vec<PermissionRequest>,
    #[serde(default)]
    pub plugin_generations: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    pub attempts: std::collections::BTreeMap<String, AgentAttemptCheckpoint>,
    #[serde(default)]
    pub degraded_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionCreateRequest {
    /// Optional externally stable id used when attaching a migrated product
    /// binding. Omitted requests retain AgentKit-assigned ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionGetRequest {
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSessionAppendRequest {
    pub session_id: String,
    pub messages: Vec<AgentMessage>,
    #[serde(default)]
    pub events: Vec<AgentEventEnvelope>,
    /// False for approval-only continuation of the current logical turn.
    #[serde(default = "default_true")]
    pub advance_turn: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionSnapshotRequest {
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionForkRequest {
    pub source_session_id: String,
    pub target_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_turn_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSession {
    pub session_id: String,
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub messages: Vec<AgentMessage>,
    pub turn_count: u64,
    #[serde(default)]
    pub events: Vec<AgentEventEnvelope>,
    #[serde(default)]
    pub next_event_sequence: u64,
    pub resource: ResourceRef,
    pub cell: ResourceCellRef,
}

impl AgentSession {
    pub fn new(
        session_id: impl Into<String>,
        profile_id: impl Into<String>,
        resource: ResourceRef,
        cell: ResourceCellRef,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            profile_id: profile_id.into(),
            title: None,
            messages: Vec::new(),
            turn_count: 0,
            events: Vec::new(),
            next_event_sequence: 0,
            resource,
            cell,
        }
    }

    pub fn trajectory(&self) -> SessionTrajectory {
        project_session_trajectory(&self.session_id, &self.events)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionTrajectoryRequest {
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionTrajectory {
    pub session_id: String,
    pub groups: Vec<SessionTrajectoryGroup>,
    #[serde(default)]
    pub metrics: TrajectoryMetrics,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryMetrics {
    pub total_events: usize,
    pub turn_count: usize,
    pub tool_call_count: usize,
    pub subagent_event_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub usage: AgentUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionTrajectoryGroup {
    pub source_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ContextProvenance>,
    pub items: Vec<SessionTrajectoryItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTrajectoryItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<AgentUsage>,
}

/// Rebuilds the model-visible message sequence from `ContextInjected` events
/// for one turn, preserving both `Prefix` and `Trailing` placement.
pub fn derive_model_messages(
    events: &[AgentEventEnvelope],
    turn_id: &str,
    transcript: &[AgentMessage],
) -> Vec<AgentMessage> {
    let injections = events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            AgentEvent::ContextInjected {
                turn_id: event_turn,
                text,
                provenance,
                placement,
            } if event_turn == turn_id && !text.trim().is_empty() => Some(
                ContextInjection::new(text.clone(), provenance.clone()).with_placement(*placement),
            ),
            _ => None,
        })
        .collect::<Vec<_>>();
    apply_injections_to_messages(&injections, transcript)
}

#[allow(clippy::too_many_lines)]
pub fn project_session_trajectory(
    session_id: &str,
    events: &[AgentEventEnvelope],
) -> SessionTrajectory {
    let mut groups: Vec<SessionTrajectoryGroup> = Vec::new();
    let mut turns = BTreeSet::new();
    let mut tool_call_count = 0usize;
    let mut subagent_event_count = 0usize;
    let mut started_at: Option<u64> = None;
    let mut ended_at: Option<u64> = None;
    let mut total_usage = AgentUsage::default();

    for envelope in events {
        if envelope.meta.timestamp_unix_ms > 0 {
            let ts = envelope.meta.timestamp_unix_ms;
            started_at = Some(started_at.map_or(ts, |prev| prev.min(ts)));
            ended_at = Some(ended_at.map_or(ts, |prev| prev.max(ts)));
        }

        if let Some(turn_id) = envelope.meta.turn_id.as_ref().filter(|t| !t.is_empty()) {
            turns.insert(turn_id.clone());
        }

        if let AgentEvent::Usage { turn_id, usage } = &envelope.event {
            if !turn_id.is_empty() {
                turns.insert(turn_id.clone());
            }
            total_usage.add(usage);
            if let Some(last_group) = groups.last_mut()
                && let Some(last_item) = last_group.items.last_mut()
                && last_item.turn_id.as_deref() == Some(turn_id.as_str())
            {
                let mut combined = last_item.usage.clone().unwrap_or_default();
                combined.add(usage);
                last_item.usage = Some(combined);
            }
            continue;
        }

        let (source_kind, provenance, turn_id, summary, call_id, subagent_id) =
            match &envelope.event {
                AgentEvent::UserMessage {
                    turn_id, content, ..
                } => (
                    "user".into(),
                    None,
                    Some(turn_id.clone()),
                    content.clone(),
                    None,
                    None,
                ),
                AgentEvent::ContextInjected {
                    turn_id,
                    text,
                    provenance,
                    ..
                } => (
                    provenance.source_kind.clone(),
                    Some(provenance.clone()),
                    Some(turn_id.clone()),
                    text.clone(),
                    None,
                    None,
                ),
                AgentEvent::ReasoningDelta { turn_id, text } => (
                    "reasoning".into(),
                    None,
                    Some(turn_id.clone()),
                    text.clone(),
                    None,
                    None,
                ),
                AgentEvent::ToolCall {
                    turn_id,
                    name,
                    call_id,
                    ..
                } => {
                    tool_call_count += 1;
                    (
                        "tool".into(),
                        None,
                        Some(turn_id.clone()),
                        format!("{name} ({call_id})"),
                        Some(call_id.clone()),
                        None,
                    )
                }
                AgentEvent::ToolResult {
                    turn_id,
                    call_id,
                    summary,
                    ..
                }
                | AgentEvent::ToolCallCompleted {
                    turn_id,
                    call_id,
                    summary,
                    ..
                } => (
                    "tool".into(),
                    None,
                    Some(turn_id.clone()),
                    summary.clone(),
                    Some(call_id.clone()),
                    None,
                ),
                AgentEvent::ApprovalRequest { request } => (
                    "approval".into(),
                    None,
                    Some(request.turn_id.clone()),
                    request.summary.clone(),
                    Some(request.action_id.clone()),
                    None,
                ),
                AgentEvent::InteractionRequested {
                    turn_id,
                    interaction,
                } => (
                    "interaction".into(),
                    None,
                    Some(turn_id.clone()),
                    interaction.prompt.clone(),
                    Some(interaction.interaction_id.clone()),
                    None,
                ),
                AgentEvent::InteractionResolved {
                    turn_id,
                    resolution,
                } => (
                    "interaction".into(),
                    None,
                    Some(turn_id.clone()),
                    format!(
                        "resolved {} (accepted={})",
                        resolution.interaction_id, resolution.accepted
                    ),
                    Some(resolution.interaction_id.clone()),
                    None,
                ),
                AgentEvent::SubAgentStatus { turn_id, status } => {
                    subagent_event_count += 1;
                    (
                        "subagent".into(),
                        None,
                        Some(turn_id.clone()),
                        status.summary.clone(),
                        None,
                        Some(status.child_run_id.clone()),
                    )
                }
                AgentEvent::FinalResponse {
                    turn_id, summary, ..
                } => (
                    "assistant".into(),
                    None,
                    Some(turn_id.clone()),
                    summary.clone(),
                    None,
                    None,
                ),
                AgentEvent::ModelDelta { turn_id, text } => (
                    "assistant".into(),
                    None,
                    Some(turn_id.clone()),
                    text.clone(),
                    None,
                    None,
                ),
                AgentEvent::Failed { turn_id, error } => (
                    "error".into(),
                    None,
                    turn_id.clone(),
                    format!("{}: {}", error.code, error.message),
                    None,
                    None,
                ),
                AgentEvent::Cancelled { turn_id } => (
                    "cancelled".into(),
                    None,
                    Some(turn_id.clone()),
                    format!("turn `{turn_id}` cancelled"),
                    None,
                    None,
                ),
                _ => continue,
            };

        if let Some(tid) = turn_id.as_ref().filter(|t| !t.is_empty()) {
            turns.insert(tid.clone());
        }

        let item = SessionTrajectoryItem {
            sequence: Some(envelope.sequence),
            turn_id,
            summary,
            event_id: (!envelope.meta.event_id.is_empty()).then(|| envelope.meta.event_id.clone()),
            parent_event_id: envelope.meta.parent_event_id.clone(),
            timestamp_unix_ms: (envelope.meta.timestamp_unix_ms > 0)
                .then_some(envelope.meta.timestamp_unix_ms),
            call_id,
            subagent_id,
            usage: None,
        };
        if let Some(last) = groups.last_mut()
            && last.source_kind == source_kind
            && last.provenance == provenance
        {
            last.items.push(item);
        } else {
            groups.push(SessionTrajectoryGroup {
                source_kind,
                provenance,
                items: vec![item],
            });
        }
    }

    let duration_ms = match (started_at, ended_at) {
        (Some(start), Some(end)) => Some(end.saturating_sub(start)),
        _ => None,
    };
    let cache_hit_ratio = total_usage.cache_hit_ratio();

    SessionTrajectory {
        session_id: session_id.to_owned(),
        groups,
        metrics: TrajectoryMetrics {
            total_events: events.len(),
            turn_count: turns.len(),
            tool_call_count,
            subagent_event_count,
            started_at_unix_ms: started_at,
            ended_at_unix_ms: ended_at,
            duration_ms,
            usage: total_usage,
            cache_hit_ratio,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AgentEvent, AgentEventMeta, AgentWireError, CONTEXT_SOURCE_ICL, ContextProvenance,
        SubAgentRunStatus, SubAgentStatusUpdate,
    };

    fn envelope(sequence: u64, event: AgentEvent) -> AgentEventEnvelope {
        AgentEventEnvelope {
            session_id: "session".into(),
            sequence,
            meta: AgentEventMeta::new(format!("e{sequence}"), "test"),
            event,
        }
    }

    #[test]
    fn model_messages_reconstruct_from_context_injected_events() {
        let transcript = vec![AgentMessage::user("hello")];
        let events = vec![
            envelope(
                1,
                AgentEvent::ContextInjected {
                    turn_id: "turn-1".into(),
                    text: "you are a helper".into(),
                    provenance: ContextProvenance::new(
                        "bot.conversation",
                        crate::CONTEXT_SOURCE_PERSONA,
                        "persona",
                        "1",
                    ),
                    placement: crate::ContextInjectionPlacement::Prefix,
                },
            ),
            envelope(
                2,
                AgentEvent::ContextInjected {
                    turn_id: "turn-1".into(),
                    text: "群聊：alice: hi".into(),
                    provenance: ContextProvenance::new(
                        "bot.conversation",
                        CONTEXT_SOURCE_ICL,
                        "group",
                        "1",
                    ),
                    placement: crate::ContextInjectionPlacement::Prefix,
                },
            ),
            envelope(
                3,
                AgentEvent::UserMessage {
                    turn_id: "turn-1".into(),
                    content: "hello".into(),
                    metadata: None,
                },
            ),
        ];
        let derived = derive_model_messages(&events, "turn-1", &transcript);
        assert_eq!(derived[0].content, "you are a helper");
        assert_eq!(derived[1].content, "群聊：alice: hi");
        assert_eq!(derived[2].content, "hello");

        let trajectory = project_session_trajectory("session", &events);
        assert_eq!(
            trajectory.groups[0].source_kind,
            crate::CONTEXT_SOURCE_PERSONA
        );
        assert_eq!(trajectory.groups[1].source_kind, CONTEXT_SOURCE_ICL);
        assert_eq!(trajectory.groups[2].source_kind, "user");
    }

    #[test]
    fn trajectory_projects_subagents_reasoning_timing_and_cache_metrics() {
        let mut e1 = envelope(
            1,
            AgentEvent::UserMessage {
                turn_id: "turn-1".into(),
                content: "inspect repo".into(),
                metadata: None,
            },
        );
        e1.meta.timestamp_unix_ms = 1_000;

        let mut e2 = envelope(
            2,
            AgentEvent::ReasoningDelta {
                turn_id: "turn-1".into(),
                text: "checking cargo layout".into(),
            },
        );
        e2.meta.timestamp_unix_ms = 1_150;
        e2.meta.parent_event_id = Some("e1".into());

        let mut e3 = envelope(
            3,
            AgentEvent::ToolCall {
                turn_id: "turn-1".into(),
                call_id: "call-1".into(),
                name: "workspace.read".into(),
                input: serde_json::json!({"path": "Cargo.toml"}),
            },
        );
        e3.meta.timestamp_unix_ms = 1_200;

        let mut e4 = envelope(
            4,
            AgentEvent::SubAgentStatus {
                turn_id: "turn-1".into(),
                status: SubAgentStatusUpdate {
                    child_run_id: "child-1".into(),
                    status: SubAgentRunStatus::Running,
                    summary: "reviewer analyzing diff".into(),
                    details: None,
                },
            },
        );
        e4.meta.timestamp_unix_ms = 1_450;

        let mut e5 = envelope(
            5,
            AgentEvent::FinalResponse {
                turn_id: "turn-1".into(),
                summary: "done".into(),
                result: None,
            },
        );
        e5.meta.timestamp_unix_ms = 1_800;

        let e6 = envelope(
            6,
            AgentEvent::Usage {
                turn_id: "turn-1".into(),
                usage: AgentUsage::with_cache(100, 40, 80, 20),
            },
        );

        let e7 = envelope(
            7,
            AgentEvent::Failed {
                turn_id: Some("turn-2".into()),
                error: AgentWireError {
                    code: "agent.timeout".into(),
                    message: "step timed out".into(),
                    retryable: true,
                },
            },
        );

        let trajectory = project_session_trajectory("sess-9", &[e1, e2, e3, e4, e5, e6, e7]);
        assert_eq!(trajectory.metrics.total_events, 7);
        assert_eq!(trajectory.metrics.turn_count, 2);
        assert_eq!(trajectory.metrics.tool_call_count, 1);
        assert_eq!(trajectory.metrics.subagent_event_count, 1);
        assert_eq!(trajectory.metrics.started_at_unix_ms, Some(1_000));
        assert_eq!(trajectory.metrics.ended_at_unix_ms, Some(1_800));
        assert_eq!(trajectory.metrics.duration_ms, Some(800));
        assert_eq!(trajectory.metrics.usage.cache_read_tokens, 80);
        assert_eq!(trajectory.metrics.cache_hit_ratio, Some(0.8));

        assert_eq!(trajectory.groups.len(), 6);
        assert_eq!(trajectory.groups[1].source_kind, "reasoning");
        assert_eq!(
            trajectory.groups[1].items[0].parent_event_id.as_deref(),
            Some("e1")
        );
        assert_eq!(
            trajectory.groups[2].items[0].call_id.as_deref(),
            Some("call-1")
        );
        assert_eq!(trajectory.groups[3].source_kind, "subagent");
        assert_eq!(
            trajectory.groups[3].items[0].subagent_id.as_deref(),
            Some("child-1")
        );
        assert_eq!(
            trajectory.groups[4].items[0].usage,
            Some(AgentUsage::with_cache(100, 40, 80, 20))
        );
        assert_eq!(trajectory.groups[5].source_kind, "error");
    }

    #[test]
    fn derive_model_messages_round_trips_prefix_and_trailing_placements() {
        let transcript = vec![
            AgentMessage::user("turn 1"),
            AgentMessage::assistant("reply 1"),
            AgentMessage::user("turn 2"),
        ];
        // Also verify legacy JSON without `placement` defaults to Prefix.
        let legacy_event: AgentEvent = serde_json::from_value(serde_json::json!({
            "type": "context_injected",
            "turn_id": "turn-2",
            "text": "cached system instructions",
            "provenance": {
                "provider_id": "prompt",
                "source_kind": "prompt",
                "source_id": "sys",
                "source_version": "1"
            }
        }))
        .unwrap();
        let events = vec![
            envelope(1, legacy_event),
            envelope(
                2,
                AgentEvent::ContextInjected {
                    turn_id: "turn-2".into(),
                    text: "volatile workspace snapshot".into(),
                    provenance: ContextProvenance::new(
                        "provider.status",
                        crate::CONTEXT_SOURCE_PROVIDER,
                        "status",
                        "2",
                    ),
                    placement: crate::ContextInjectionPlacement::Trailing,
                },
            ),
        ];

        let derived = derive_model_messages(&events, "turn-2", &transcript);
        assert_eq!(derived.len(), 5);
        assert_eq!(derived[0].content, "cached system instructions");
        assert!(!crate::is_trailing_context_message(&derived[0]));
        assert_eq!(derived[1].content, "turn 1");
        assert_eq!(derived[2].content, "reply 1");
        assert_eq!(derived[3].content, "volatile workspace snapshot");
        assert!(crate::is_trailing_context_message(&derived[3]));
        assert_eq!(derived[4].content, "turn 2");
    }
}
