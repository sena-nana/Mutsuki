use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    AgentMemoryRecord, AgentMessage, AgentRole, AgentToolDescriptor, ResourceRef, SessionVersion,
};

pub const CONTEXT_SOURCE_ICL: &str = "icl";
pub const CONTEXT_SOURCE_IDENTIFIERS: &str = "identifiers";
pub const CONTEXT_SOURCE_PERSONA: &str = "persona";
pub const CONTEXT_SOURCE_MEMORY: &str = "memory";
pub const CONTEXT_SOURCE_SKILL: &str = "skill";
pub const CONTEXT_SOURCE_KNOWLEDGE: &str = "knowledge";
pub const CONTEXT_SOURCE_PROMPT: &str = "prompt";
pub const CONTEXT_SOURCE_PROVIDER: &str = "context_provider";
pub const AGENT_MESSAGE_CONTEXT_INJECTIONS_META: &str = "context_injections";
pub const AGENT_MESSAGE_CONTEXT_PLACEMENT_META: &str = "mutsuki.context_placement";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBudget {
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub max_items: Option<u32>,
}

/// First-class prompt prefix caching policy propagated from `AgentRuntimeProfile`
/// through `AgentLoop` into protocol model adapters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCachePolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub deterministic_tool_order: bool,
    #[serde(default)]
    pub anthropic_ephemeral_breakpoints: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_key_prefix: Option<String>,
}

impl ContextCachePolicy {
    pub fn harness_default() -> Self {
        Self {
            enabled: true,
            deterministic_tool_order: true,
            anthropic_ephemeral_breakpoints: true,
            cache_key_prefix: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextPriority {
    Required,
    High,
    Normal,
    Low,
}

impl ContextPriority {
    pub const fn rank(&self) -> u8 {
        match self {
            Self::Required => 0,
            Self::High => 1,
            Self::Normal => 2,
            Self::Low => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextProvenance {
    pub provider_id: String,
    pub source_kind: String,
    pub source_id: String,
    pub source_version: String,
}

impl ContextProvenance {
    pub fn new(
        provider_id: impl Into<String>,
        source_kind: impl Into<String>,
        source_id: impl Into<String>,
        source_version: impl Into<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            source_kind: source_kind.into(),
            source_id: source_id.into(),
            source_version: source_version.into(),
        }
    }
}

/// Controls where an injected context block is positioned in the model message
/// sequence. `Prefix` injections are prepended ahead of the transcript (for
/// cache-stable system instructions), while `Trailing` injections are placed
/// after prior transcript history so volatile turn context does not invalidate
/// prompt prefix caches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextInjectionPlacement {
    #[default]
    Prefix,
    Trailing,
}

impl ContextInjectionPlacement {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prefix => "prefix",
            Self::Trailing => "trailing",
        }
    }
}

/// Reads the context placement metadata tag from a projected `AgentMessage`.
pub fn message_context_placement(message: &AgentMessage) -> Option<ContextInjectionPlacement> {
    message
        .metadata
        .as_ref()
        .and_then(|meta| meta.get(AGENT_MESSAGE_CONTEXT_PLACEMENT_META))
        .and_then(Value::as_str)
        .and_then(|value| match value {
            "prefix" => Some(ContextInjectionPlacement::Prefix),
            "trailing" => Some(ContextInjectionPlacement::Trailing),
            _ => None,
        })
}

/// Returns true when `message` is a system message tagged for trailing
/// placement after prior transcript history.
pub fn is_trailing_context_message(message: &AgentMessage) -> bool {
    message.role == AgentRole::System
        && message_context_placement(message) == Some(ContextInjectionPlacement::Trailing)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInjection {
    pub text: String,
    pub provenance: ContextProvenance,
    #[serde(default)]
    pub placement: ContextInjectionPlacement,
}

impl ContextInjection {
    pub fn new(text: impl Into<String>, provenance: ContextProvenance) -> Self {
        Self {
            text: text.into(),
            provenance,
            placement: ContextInjectionPlacement::Prefix,
        }
    }

    pub fn trailing(text: impl Into<String>, provenance: ContextProvenance) -> Self {
        Self {
            text: text.into(),
            provenance,
            placement: ContextInjectionPlacement::Trailing,
        }
    }

    pub fn with_placement(mut self, placement: ContextInjectionPlacement) -> Self {
        self.placement = placement;
        self
    }
}

/// Model-visible injection declared on a user message instead of stuffed into
/// the user text. Agent context records each entry as `ContextInjected`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessageContextInjection {
    pub source_kind: String,
    pub text: String,
    #[serde(default)]
    pub source_id: String,
    #[serde(default)]
    pub placement: ContextInjectionPlacement,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextItemRef {
    pub item_id: String,
    pub category: String,
    pub summary: String,
    #[serde(default)]
    pub details: Option<ResourceRef>,
    pub priority: ContextPriority,
    pub estimated_tokens: u64,
    pub estimated_bytes: u64,
    pub provenance: ContextProvenance,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub placement: ContextInjectionPlacement,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextProviderSpec {
    pub provider_id: String,
    pub priority: ContextPriority,
    pub required: bool,
    #[serde(default)]
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextProviderBatchRequest {
    pub session_id: String,
    pub turn_id: String,
    pub session_version: SessionVersion,
    pub providers: Vec<ContextProviderSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextDecisionKind {
    Included,
    DroppedBudget,
    DroppedOptionalProviderFailure,
    CompactionRequired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextDecision {
    pub item_id: String,
    pub decision: ContextDecisionKind,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextPlan {
    pub session_id: String,
    pub turn_id: String,
    pub session_version: SessionVersion,
    pub budget: ContextBudget,
    pub items: Vec<ContextItemRef>,
    pub decisions: Vec<ContextDecision>,
    pub total_tokens: u64,
    pub total_bytes: u64,
    pub stable_hash: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionRequest {
    pub session_id: String,
    pub turn_id: String,
    pub source_snapshot: ResourceRef,
    pub target_budget: ContextBudget,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionResult {
    pub compacted_snapshot: ResourceRef,
    pub summary: String,
    pub provenance: ContextProvenance,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentContextCompactionConfig {
    pub service_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_hint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentContextBuildRequest {
    pub profile_id: String,
    pub messages: Vec<AgentMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub max_context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<AgentContextCompactionConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_instructions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_fragments: Vec<crate::AgentPromptFragment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_template_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_query: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ContextProviderSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub knowledge: Option<crate::RetrievalQuery>,
    #[serde(default)]
    pub discover_skills: bool,
    /// Explicit skill ids to load. `None` keeps the default discovery cap.
    /// `Some(ids)` loads those ids without the default cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_ids: Option<Vec<String>>,
    /// Persona few-shot turns, even length, alternating user/assistant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub begin_dialogs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_version: Option<SessionVersion>,
}

impl AgentContextBuildRequest {
    pub fn new(profile_id: impl Into<String>, messages: Vec<AgentMessage>) -> Self {
        Self {
            profile_id: profile_id.into(),
            messages,
            session_id: None,
            turn_id: None,
            max_context_tokens: None,
            compaction: None,
            metadata: None,
            system_instructions: Vec::new(),
            prompt_fragments: Vec::new(),
            prompt_template_id: None,
            memory_query: None,
            providers: Vec::new(),
            knowledge: None,
            discover_skills: false,
            skill_ids: None,
            begin_dialogs: Vec::new(),
            session_version: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentContext {
    pub profile_id: String,
    pub messages: Vec<AgentMessage>,
    #[serde(default)]
    pub tools: Vec<AgentToolDescriptor>,
    #[serde(default)]
    pub memories: Vec<AgentMemoryRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub injections: Vec<ContextInjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_plan: Option<ContextPlan>,
    #[serde(default)]
    pub preparation_usage: crate::AgentUsage,
    #[serde(default)]
    pub preparation_cost_microunits: u64,
}

impl AgentContext {
    /// Projects the model-visible message list: recorded injections first, then
    /// the prepared transcript. Injections already present as system messages
    /// are not duplicated.
    pub fn model_messages(&self) -> Vec<AgentMessage> {
        apply_injections_to_messages(&self.injections, &self.messages)
    }
}

/// Applies context injections to a transcript so the model request matches the
/// session log projection. `Prefix` injections are prepended at index 0 ahead
/// of the transcript; `Trailing` injections are placed after prior transcript
/// history right before a trailing user message (or appended at the end) with
/// `AGENT_MESSAGE_CONTEXT_PLACEMENT_META` set to `"trailing"`.
pub fn apply_injections_to_messages(
    injections: &[ContextInjection],
    transcript: &[AgentMessage],
) -> Vec<AgentMessage> {
    let mut messages = transcript.to_vec();
    let mut prefix_injections = Vec::new();
    let mut trailing_injections = Vec::new();
    for injection in injections {
        if injection.text.trim().is_empty() {
            continue;
        }
        match injection.placement {
            ContextInjectionPlacement::Prefix => prefix_injections.push(injection),
            ContextInjectionPlacement::Trailing => trailing_injections.push(injection),
        }
    }
    for injection in prefix_injections.into_iter().rev() {
        if messages
            .iter()
            .any(|message| message.role == AgentRole::System && message.content == injection.text)
        {
            continue;
        }
        messages.insert(0, AgentMessage::system(injection.text.clone()));
    }
    if !trailing_injections.is_empty() {
        let mut insert_at = if messages
            .last()
            .is_some_and(|message| message.role == AgentRole::User)
        {
            messages.len() - 1
        } else {
            messages.len()
        };
        for injection in trailing_injections {
            if messages.iter().any(|message| {
                message.role == AgentRole::System && message.content == injection.text
            }) {
                continue;
            }
            let mut message = AgentMessage::system(injection.text.clone());
            message.metadata = Some(serde_json::json!({
                AGENT_MESSAGE_CONTEXT_PLACEMENT_META: ContextInjectionPlacement::Trailing.as_str(),
            }));
            messages.insert(insert_at, message);
            insert_at += 1;
        }
    }
    messages
}

pub fn injections_from_user_metadata(
    messages: &[AgentMessage],
    provider_id: &str,
    source_version: &str,
) -> Vec<ContextInjection> {
    let Some(metadata) = messages
        .iter()
        .rev()
        .find(|message| message.role == AgentRole::User)
        .and_then(|message| message.metadata.as_ref())
    else {
        return Vec::new();
    };
    let Some(entries) = metadata
        .get(AGENT_MESSAGE_CONTEXT_INJECTIONS_META)
        .cloned()
        .and_then(|value| serde_json::from_value::<Vec<AgentMessageContextInjection>>(value).ok())
    else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|entry| !entry.text.trim().is_empty())
        .map(|entry| {
            let source_id = if entry.source_id.trim().is_empty() {
                entry.source_kind.clone()
            } else {
                entry.source_id
            };
            ContextInjection::new(
                entry.text,
                ContextProvenance::new(provider_id, entry.source_kind, source_id, source_version),
            )
            .with_placement(entry.placement)
        })
        .collect()
}

pub fn injections_from_context_plan(plan: &ContextPlan) -> Vec<ContextInjection> {
    plan.items
        .iter()
        .filter(|item| !item.summary.trim().is_empty())
        .map(|item| {
            ContextInjection::new(item.summary.clone(), item.provenance.clone())
                .with_placement(item.placement)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn user_metadata_and_plan_become_injections_and_model_messages() {
        let mut user = AgentMessage::user("hello");
        user.metadata = Some(json!({
            AGENT_MESSAGE_CONTEXT_INJECTIONS_META: [
                {"source_kind": CONTEXT_SOURCE_ICL, "text": "群聊：alice: hi", "source_id": "group"},
                {"source_kind": CONTEXT_SOURCE_PERSONA, "text": "you are a helper"}
            ]
        }));
        let from_meta = injections_from_user_metadata(&[user.clone()], "bot.conversation", "3");
        assert_eq!(from_meta.len(), 2);
        assert_eq!(from_meta[0].provenance.source_kind, CONTEXT_SOURCE_ICL);
        assert_eq!(from_meta[1].provenance.source_id, CONTEXT_SOURCE_PERSONA);

        let plan = ContextPlan {
            session_id: "s".into(),
            turn_id: "t".into(),
            session_version: SessionVersion(3),
            budget: ContextBudget::default(),
            items: vec![ContextItemRef {
                item_id: "provider:git".into(),
                category: "provider".into(),
                summary: "main @ abc (1 change(s))".into(),
                details: None,
                priority: ContextPriority::Normal,
                estimated_tokens: 8,
                estimated_bytes: 32,
                provenance: ContextProvenance::new(
                    "mutsuki.agent.context.git",
                    CONTEXT_SOURCE_PROVIDER,
                    "mutsuki.agent.context.git",
                    "3",
                ),
                required: false,
                placement: ContextInjectionPlacement::Prefix,
            }],
            decisions: Vec::new(),
            total_tokens: 8,
            total_bytes: 32,
            stable_hash: "hash".into(),
        };
        let mut injections = from_meta;
        injections.extend(injections_from_context_plan(&plan));
        let context = AgentContext {
            profile_id: "p".into(),
            messages: vec![user],
            tools: Vec::new(),
            memories: Vec::new(),
            rendered_prompt: None,
            injections,
            context_plan: Some(plan),
            preparation_usage: crate::AgentUsage::default(),
            preparation_cost_microunits: 0,
        };
        let model = context.model_messages();
        assert_eq!(model[0].role, AgentRole::System);
        assert!(model.iter().any(|message| message.content.contains("群聊")));
        assert!(
            model
                .iter()
                .any(|message| message.content.contains("main @ abc"))
        );
        assert_eq!(
            model.last().map(|message| message.content.as_str()),
            Some("hello")
        );
    }

    #[test]
    fn trailing_injections_stay_after_transcript_history_and_preserve_prefix_defaults() {
        let mut turn2_user = AgentMessage::user("fix the failing test");
        turn2_user.metadata = Some(json!({
            AGENT_MESSAGE_CONTEXT_INJECTIONS_META: [
                {"source_kind": CONTEXT_SOURCE_PERSONA, "text": "stable system prompt"},
                {"source_kind": CONTEXT_SOURCE_PROVIDER, "text": "active editor state", "source_id": "editor", "placement": "trailing"}
            ]
        }));
        let transcript = vec![
            AgentMessage::user("first question"),
            AgentMessage::assistant("first answer"),
            turn2_user,
        ];
        let mut injections = injections_from_user_metadata(&transcript, "ctx.turn", "4");
        assert_eq!(injections.len(), 2);
        assert_eq!(injections[0].placement, ContextInjectionPlacement::Prefix);
        assert_eq!(injections[1].placement, ContextInjectionPlacement::Trailing);

        let plan = ContextPlan {
            session_id: "s".into(),
            turn_id: "t".into(),
            session_version: SessionVersion(4),
            budget: ContextBudget::default(),
            items: vec![
                ContextItemRef {
                    item_id: "provider:rules".into(),
                    category: "provider".into(),
                    summary: "workspace policy".into(),
                    details: None,
                    priority: ContextPriority::High,
                    estimated_tokens: 4,
                    estimated_bytes: 16,
                    provenance: ContextProvenance::new(
                        "provider.rules",
                        CONTEXT_SOURCE_PROVIDER,
                        "rules",
                        "4",
                    ),
                    required: false,
                    placement: ContextInjectionPlacement::Prefix,
                },
                ContextItemRef {
                    item_id: "provider:status".into(),
                    category: "provider".into(),
                    summary: "branch dirty (2 files)".into(),
                    details: None,
                    priority: ContextPriority::Normal,
                    estimated_tokens: 6,
                    estimated_bytes: 24,
                    provenance: ContextProvenance::new(
                        "provider.status",
                        CONTEXT_SOURCE_PROVIDER,
                        "status",
                        "4",
                    ),
                    required: false,
                    placement: ContextInjectionPlacement::Trailing,
                },
            ],
            decisions: Vec::new(),
            total_tokens: 10,
            total_bytes: 40,
            stable_hash: "h".into(),
        };
        injections.extend(injections_from_context_plan(&plan));
        let context = AgentContext {
            profile_id: "p".into(),
            messages: transcript.clone(),
            tools: Vec::new(),
            memories: Vec::new(),
            rendered_prompt: None,
            injections: injections.clone(),
            context_plan: Some(plan),
            preparation_usage: crate::AgentUsage::default(),
            preparation_cost_microunits: 0,
        };
        let model = context.model_messages();
        assert_eq!(model.len(), 7);
        assert_eq!(model[0].role, AgentRole::System);
        assert_eq!(model[0].content, "stable system prompt");
        assert!(!is_trailing_context_message(&model[0]));
        assert_eq!(model[1].role, AgentRole::System);
        assert_eq!(model[1].content, "workspace policy");
        assert!(!is_trailing_context_message(&model[1]));
        assert_eq!(model[2].content, "first question");
        assert_eq!(model[3].content, "first answer");
        assert_eq!(model[4].role, AgentRole::System);
        assert_eq!(model[4].content, "active editor state");
        assert!(is_trailing_context_message(&model[4]));
        assert_eq!(model[5].role, AgentRole::System);
        assert_eq!(model[5].content, "branch dirty (2 files)");
        assert!(is_trailing_context_message(&model[5]));
        assert_eq!(model[6].role, AgentRole::User);
        assert_eq!(model[6].content, "fix the failing test");
    }

    #[test]
    fn trailing_injections_append_at_end_when_transcript_has_no_trailing_user() {
        let injections = vec![
            ContextInjection::new(
                "stable system prompt",
                ContextProvenance::new("prompt", CONTEXT_SOURCE_PROMPT, "sys", "1"),
            ),
            ContextInjection::trailing(
                "active editor state",
                ContextProvenance::new("provider.editor", CONTEXT_SOURCE_PROVIDER, "editor", "4"),
            ),
            ContextInjection::trailing(
                "branch dirty (2 files)",
                ContextProvenance::new("provider.status", CONTEXT_SOURCE_PROVIDER, "status", "4"),
            ),
        ];
        let tool_transcript = vec![
            AgentMessage::user("first question"),
            AgentMessage::assistant("calling tool"),
            AgentMessage {
                role: AgentRole::Tool,
                content: "tool output".into(),
                name: Some("read".into()),
                metadata: None,
                parts: Vec::new(),
            },
        ];
        let after_tool = apply_injections_to_messages(&injections, &tool_transcript);
        assert_eq!(after_tool.len(), 6);
        assert_eq!(after_tool[0].content, "stable system prompt");
        assert!(!is_trailing_context_message(&after_tool[0]));
        assert_eq!(after_tool[1].content, "first question");
        assert_eq!(after_tool[2].content, "calling tool");
        assert_eq!(after_tool[3].content, "tool output");
        assert_eq!(after_tool[4].content, "active editor state");
        assert!(is_trailing_context_message(&after_tool[4]));
        assert_eq!(after_tool[5].content, "branch dirty (2 files)");
        assert!(is_trailing_context_message(&after_tool[5]));
    }

    #[test]
    fn legacy_json_without_placement_or_query_deserializes_with_defaults() {
        let injection: ContextInjection = serde_json::from_value(json!({
            "text": "rules",
            "provenance": {
                "provider_id": "p",
                "source_kind": "prompt",
                "source_id": "s",
                "source_version": "1"
            }
        }))
        .unwrap();
        assert_eq!(injection.placement, ContextInjectionPlacement::Prefix);

        let batch: ContextProviderBatchRequest = serde_json::from_value(json!({
            "session_id": "s",
            "turn_id": "t",
            "session_version": 1,
            "providers": [
                {
                    "provider_id": "search",
                    "priority": "normal",
                    "required": false
                }
            ]
        }))
        .unwrap();
        assert_eq!(batch.query, None);
        assert_eq!(batch.providers[0].query, None);

        let provider_result: crate::ContextProviderResult = serde_json::from_value(json!({
            "provider_id": "search",
            "summary": "result",
            "estimated_tokens": 4,
            "priority": 0,
            "required": false
        }))
        .unwrap();
        assert_eq!(provider_result.placement, ContextInjectionPlacement::Prefix);

        let run_req: crate::AgentRunRequest = serde_json::from_value(json!({
            "profile_id": "p",
            "messages": []
        }))
        .unwrap();
        assert_eq!(
            run_req.approval_denial_policy,
            crate::ApprovalDenialPolicy::CancelRun
        );
    }
}
