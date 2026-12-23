//! Anthropic Messages protocol Adapter.
//!
//! Implements `ModelProtocolAdapter` for Anthropic Console API keys (`x-api-key`).
//! Hosts inject credentials and provider endpoints; this crate does not read env
//! vars or ship default secrets.
// Pedantic lints below are inherited from the workspace and still fire in this
// package. They are listed explicitly so the remaining debt stays auditable and
// every other pedantic lint keeps failing the build.
#![allow(
    clippy::map_unwrap_or,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::needless_continue,
    clippy::too_many_lines
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use mutsuki_agent_adapter_api::{
    CredentialBroker, MAX_INLINE_MEDIA_BYTES, MAX_INLINE_TEXT_DOCUMENT_BYTES, ModelAdapterFuture,
    ModelProtocolAdapter, ModelStreamFuture, ModelStreamSink, decode_utf8_document_text,
    encode_base64, is_text_document_mime, read_resource_bytes,
};
use mutsuki_agent_contracts::{
    AgentContentPart, AgentMessage, AgentModelGenerateResult, AgentModelStopReason,
    AgentModelStreamResult, AgentRole, AgentToolCall, AgentToolResultMetadata, AgentUsage,
    ModelCapability, ModelGenerateRequest, ModelProtocolAdapterDescriptor, ModelStreamEvent,
    ProtocolError, ProtocolErrorClass, ProviderInstanceDescriptor, is_trailing_context_message,
};
use reqwest::Client;
use serde_json::{Value, json};

pub const ADAPTER_ID: &str = "anthropic-messages";
pub const PROTOCOL: &str = "anthropic.messages";
pub const RUNNER_ID: &str = "mutsuki.agent.adapter.anthropic-messages.runner";
pub const DEFAULT_ENDPOINT: &str = "https://api.anthropic.com";
pub const DEFAULT_MODEL: &str = "claude-sonnet-4-20250514";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS_STANDARD: u64 = 8_192;
const DEFAULT_MAX_TOKENS_EXTENDED: u64 = 16_384;
const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 250;
const MAX_RETRY_DELAY_MS: u64 = 60_000;
const MAX_ERROR_BODY_CHARS: usize = 2048;

#[derive(Clone)]
pub struct AnthropicMessagesAdapter {
    descriptor: ModelProtocolAdapterDescriptor,
    credentials: Arc<dyn CredentialBroker>,
    client: Client,
}

impl AnthropicMessagesAdapter {
    pub fn new(
        descriptor: ModelProtocolAdapterDescriptor,
        credentials: Arc<dyn CredentialBroker>,
    ) -> Result<Self, ProtocolError> {
        if descriptor.adapter_id.trim().is_empty() || descriptor.runner_id.trim().is_empty() {
            return Err(error(
                "agent.adapter.invalid_config",
                ProtocolErrorClass::NonRetryable,
                "adapter and runner ids are required",
            ));
        }
        mutsuki_agent_sdk::ensure_http_crypto_provider();
        let client = Client::builder()
            .build()
            .map_err(|err| transport_error(&err))?;
        Ok(Self {
            descriptor,
            credentials,
            client,
        })
    }

    pub fn default_descriptor() -> ModelProtocolAdapterDescriptor {
        ModelProtocolAdapterDescriptor {
            adapter_id: ADAPTER_ID.into(),
            protocol: PROTOCOL.into(),
            version: "1".into(),
            runner_id: RUNNER_ID.into(),
            capability: ModelCapability {
                context_window: 200_000,
                streaming: true,
                images: true,
                tools: true,
                structured_output: false,
                reasoning: true,
                ..ModelCapability::default()
            },
        }
    }

    async fn send_request(
        &self,
        provider: &ProviderInstanceDescriptor,
        request: ModelGenerateRequest,
        stream: bool,
    ) -> Result<(reqwest::Response, u64), ProtocolError> {
        let endpoint = messages_endpoint(provider)?;
        let credential = self
            .credentials
            .resolve(provider.credential.clone())
            .await?;
        let timeout_ms = provider
            .compatibility
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(30_000);
        let retries = provider
            .compatibility
            .get("max_retries")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .min(3);
        let retry_base_delay_ms = provider
            .compatibility
            .get("retry_base_delay_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_RETRY_BASE_DELAY_MS);
        let payload = messages_payload_with_stream(request, stream)?;
        for attempt in 0..=retries {
            let mut builder = self
                .client
                .post(endpoint.clone())
                .header("x-api-key", credential.expose_secret())
                .header("anthropic-version", ANTHROPIC_VERSION)
                .header("content-type", "application/json")
                .json(&payload);
            if !stream {
                builder = builder.timeout(Duration::from_millis(timeout_ms));
            }
            for (name, value) in &provider.headers {
                builder = builder.header(name, value);
            }
            let sent = if stream {
                if let Ok(res) =
                    tokio::time::timeout(Duration::from_millis(timeout_ms), builder.send()).await
                {
                    res
                } else {
                    if attempt < retries {
                        let delay =
                            compute_retry_delay_with_jitter(attempt, retry_base_delay_ms, None);
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        continue;
                    }
                    return Err(error(
                        "agent.adapter.transport",
                        ProtocolErrorClass::Timeout,
                        "model request timed out",
                    ));
                }
            } else {
                builder.send().await
            };
            match sent {
                Ok(response) if response.status().is_success() => {
                    return Ok((response, timeout_ms));
                }
                Ok(response)
                    if retryable_status(response.status().as_u16()) && attempt < retries =>
                {
                    let retry_after_ms = parse_retry_after_ms(response.headers());
                    let delay = compute_retry_delay_with_jitter(
                        attempt,
                        retry_base_delay_ms,
                        retry_after_ms,
                    );
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    continue;
                }
                Ok(response) => {
                    return Err(http_error_from_response(response).await);
                }
                Err(err) if (err.is_timeout() || err.is_connect()) && attempt < retries => {
                    let delay = compute_retry_delay_with_jitter(attempt, retry_base_delay_ms, None);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    continue;
                }
                Err(err) => return Err(transport_error(&err)),
            }
        }
        Err(error(
            "agent.adapter.retry_exhausted",
            ProtocolErrorClass::Retryable,
            "model request retry budget was exhausted",
        ))
    }

    async fn request(
        &self,
        provider: ProviderInstanceDescriptor,
        request: ModelGenerateRequest,
    ) -> Result<Value, ProtocolError> {
        let (response, _) = self.send_request(&provider, request, false).await?;
        response.json().await.map_err(|_| {
            error(
                "agent.adapter.invalid_response",
                ProtocolErrorClass::Protocol,
                "response body is not valid JSON",
            )
        })
    }

    async fn stream_request_with_sink(
        &self,
        provider: ProviderInstanceDescriptor,
        request: ModelGenerateRequest,
        sink: ModelStreamSink,
    ) -> Result<AgentModelGenerateResult, ProtocolError> {
        let (mut response, timeout_ms) = self.send_request(&provider, request, true).await?;
        let is_json = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));
        if is_json {
            let body: Value = response.json().await.map_err(|_| {
                error(
                    "agent.adapter.invalid_response",
                    ProtocolErrorClass::Protocol,
                    "response body is not valid JSON",
                )
            })?;
            let parsed = parse_messages_response(body)?;
            let mut seq = 0_u64;
            if let Some(reasoning) = parsed.reasoning.as_deref()
                && !reasoning.is_empty()
            {
                seq += 1;
                sink(ModelStreamEvent::ReasoningDelta {
                    sequence: seq,
                    text: reasoning.to_owned(),
                });
            }
            if !parsed.message.content.is_empty() {
                seq += 1;
                sink(ModelStreamEvent::MessageDelta {
                    sequence: seq,
                    text: parsed.message.content.clone(),
                });
            }
            seq += 1;
            sink(ModelStreamEvent::Usage {
                sequence: seq,
                value: parsed.usage.clone(),
            });
            return Ok(parsed);
        }
        let idle_timeout = Duration::from_millis(timeout_ms);
        let mut accumulator = AnthropicSseAccumulator::default();
        let mut buffer = Vec::new();
        let mut current_event: Option<String> = None;
        let mut done = false;

        while !done {
            let next_chunk = tokio::time::timeout(idle_timeout, response.chunk())
                .await
                .map_err(|_| {
                    error(
                        "agent.adapter.transport",
                        ProtocolErrorClass::Timeout,
                        "model stream chunk timed out",
                    )
                })?
                .map_err(|err| transport_error(&err))?;

            let Some(chunk) = next_chunk else {
                break;
            };
            buffer.extend_from_slice(&chunk);
            while let Some(newline_pos) = buffer.iter().position(|&byte| byte == b'\n') {
                let mut line_bytes = buffer.drain(..=newline_pos).collect::<Vec<u8>>();
                if line_bytes.last() == Some(&b'\n') {
                    line_bytes.pop();
                }
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                let line = String::from_utf8_lossy(&line_bytes);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    current_event = None;
                    continue;
                }
                if let Some(ev) = trimmed.strip_prefix("event:").map(str::trim) {
                    current_event = Some(ev.to_owned());
                    continue;
                }
                if let Some(data) = trimmed.strip_prefix("data:").map(str::trim)
                    && accumulator.push_data(current_event.as_deref(), data, sink.as_ref())?
                {
                    done = true;
                    break;
                }
            }
        }

        if !done && !buffer.is_empty() {
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
            let line = String::from_utf8_lossy(&buffer);
            if let Some(data) = line.trim().strip_prefix("data:").map(str::trim) {
                let _ = accumulator.push_data(current_event.as_deref(), data, sink.as_ref())?;
            }
        }

        accumulator.finish(sink.as_ref())
    }
}

impl ModelProtocolAdapter for AnthropicMessagesAdapter {
    fn descriptor(&self) -> &ModelProtocolAdapterDescriptor {
        &self.descriptor
    }

    fn generate(
        &self,
        provider: ProviderInstanceDescriptor,
        request: ModelGenerateRequest,
    ) -> ModelAdapterFuture {
        let adapter = self.clone();
        Box::pin(async move {
            let body = adapter.request(provider, request).await?;
            parse_messages_response(body)
        })
    }

    fn stream(
        &self,
        provider: ProviderInstanceDescriptor,
        request: ModelGenerateRequest,
    ) -> ModelStreamFuture {
        let adapter = self.clone();
        Box::pin(async move {
            let events = Arc::new(std::sync::Mutex::new(Vec::new()));
            let events_sink = Arc::clone(&events);
            let sink: ModelStreamSink = Arc::new(move |event| {
                events_sink
                    .lock()
                    .expect("stream event collector poisoned")
                    .push(event);
            });
            adapter
                .stream_request_with_sink(provider, request, sink)
                .await?;
            let collected = events
                .lock()
                .expect("stream event collector poisoned")
                .clone();
            Ok(collected)
        })
    }

    fn stream_with_sink(
        &self,
        provider: ProviderInstanceDescriptor,
        request: ModelGenerateRequest,
        sink: ModelStreamSink,
    ) -> ModelAdapterFuture {
        let adapter = self.clone();
        Box::pin(async move {
            adapter
                .stream_request_with_sink(provider, request, sink)
                .await
        })
    }
}

/// Resolve endpoint from an explicit override, else the public Anthropic default.
/// Hosts/products may resolve env overrides before calling this helper.
pub fn resolve_endpoint(override_endpoint: Option<&str>) -> String {
    override_endpoint
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_string())
}

pub fn provider_descriptor(
    provider_id: impl Into<String>,
    endpoint: &str,
    credential: mutsuki_agent_contracts::CredentialRef,
    model: &str,
) -> ProviderInstanceDescriptor {
    let mut models = BTreeMap::new();
    models.insert(
        model.to_string(),
        ModelCapability {
            context_window: 200_000,
            streaming: true,
            tools: true,
            images: true,
            structured_output: false,
            reasoning: true,
            ..ModelCapability::default()
        },
    );
    ProviderInstanceDescriptor {
        provider_id: provider_id.into(),
        adapter_id: ADAPTER_ID.into(),
        endpoint: endpoint.to_string(),
        credential,
        models,
        headers: BTreeMap::new(),
        compatibility: BTreeMap::from([
            ("timeout_ms".into(), json!(30_000)),
            ("max_retries".into(), json!(1)),
        ]),
        remote_execution_allowed: true,
    }
}

fn messages_endpoint(provider: &ProviderInstanceDescriptor) -> Result<String, ProtocolError> {
    let base = provider.endpoint.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(error(
            "agent.adapter.invalid_endpoint",
            ProtocolErrorClass::NonRetryable,
            "provider endpoint is empty",
        ));
    }
    let loopback = base.contains("127.0.0.1") || base.contains("localhost");
    if !(base.starts_with("https://") || (loopback && base.starts_with("http://"))) {
        return Err(error(
            "agent.adapter.invalid_endpoint",
            ProtocolErrorClass::NonRetryable,
            "provider endpoint must use https except for loopback conformance tests",
        ));
    }
    if base.ends_with("/v1/messages") {
        Ok(base.to_string())
    } else if base.ends_with("/v1") {
        Ok(format!("{base}/messages"))
    } else {
        Ok(format!("{base}/v1/messages"))
    }
}

#[cfg(test)]
fn messages_payload(value: ModelGenerateRequest) -> Result<Value, ProtocolError> {
    messages_payload_with_stream(value, false)
}

fn messages_payload_with_stream(
    value: ModelGenerateRequest,
    stream: bool,
) -> Result<Value, ProtocolError> {
    let mut messages = Vec::new();
    let mut tool_uses = BTreeSet::new();
    let mut tool_results = BTreeSet::new();
    let mut index = 0;
    while index < value.request.messages.len() {
        let message = &value.request.messages[index];
        match message.role {
            AgentRole::System => {
                if is_trailing_context_message(message) && !message.content.is_empty() {
                    push_anthropic_user_message(
                        &mut messages,
                        json!({
                            "role": "user",
                            "content": [{"type": "text", "text": message.content}],
                        }),
                    );
                }
            }
            AgentRole::User => {
                push_anthropic_user_message(
                    &mut messages,
                    anthropic_user_message_payload(message)?,
                );
            }
            AgentRole::Assistant => {
                let tool_calls = assistant_tool_calls(message)?;
                let thinking_text = message
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("reasoning_content").or_else(|| m.get("reasoning")))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let thinking_sig = message
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("reasoning_signature"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if tool_calls.is_empty() && !(thinking_text.is_some() && thinking_sig.is_some()) {
                    messages.push(json!({
                        "role": "assistant",
                        "content": message.content,
                    }));
                } else {
                    let mut content = Vec::new();
                    if let (Some(thinking), Some(signature)) = (thinking_text, thinking_sig) {
                        content.push(json!({
                            "type": "thinking",
                            "thinking": thinking,
                            "signature": signature,
                        }));
                    }
                    if !message.content.is_empty() {
                        content.push(json!({"type": "text", "text": &message.content}));
                    }
                    for call in tool_calls {
                        validate_tool_call(&call, &mut tool_uses)?;
                        content.push(json!({
                            "type": "tool_use",
                            "id": call.call_id,
                            "name": call.name,
                            "input": call.input,
                        }));
                    }
                    messages.push(json!({
                        "role": "assistant",
                        "content": content,
                    }));
                }
            }
            AgentRole::Tool => {
                let mut content = Vec::new();
                while index < value.request.messages.len()
                    && value.request.messages[index].role == AgentRole::Tool
                {
                    let tool_message = &value.request.messages[index];
                    let metadata = tool_result_metadata(tool_message)?;
                    if !tool_uses.contains(&metadata.call_id) {
                        return Err(invalid_request(format!(
                            "tool_result `{}` does not reference an earlier tool_use",
                            metadata.call_id
                        )));
                    }
                    if !tool_results.insert(metadata.call_id.clone()) {
                        return Err(invalid_request(format!(
                            "duplicate tool_result id `{}`",
                            metadata.call_id
                        )));
                    }
                    if metadata.is_error != metadata.error.is_some() {
                        return Err(invalid_request(format!(
                            "tool_result `{}` has inconsistent error metadata",
                            metadata.call_id
                        )));
                    }
                    let mut block = json!({
                        "type": "tool_result",
                        "tool_use_id": metadata.call_id,
                        "content": tool_message.content,
                    });
                    if metadata.is_error {
                        block["is_error"] = Value::Bool(true);
                    }
                    content.push(block);
                    index += 1;
                }
                push_anthropic_user_message(
                    &mut messages,
                    json!({"role": "user", "content": content}),
                );
                continue;
            }
        }
        index += 1;
    }
    if let Some(unresolved) = tool_uses.difference(&tool_results).next() {
        return Err(invalid_request(format!(
            "tool_use `{unresolved}` is missing its tool_result"
        )));
    }
    let mut max_tokens = value
        .request
        .max_output_tokens
        .unwrap_or_else(|| default_max_tokens(&value.request.model));
    let cache_policy = value.request.cache_policy.as_ref().filter(|p| p.enabled);
    if cache_policy.is_some_and(|p| p.anthropic_ephemeral_breakpoints) {
        apply_rolling_message_cache_breakpoint(&mut messages);
    }
    let explicit_budget = value
        .request
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("thinking_budget_tokens"))
        .and_then(Value::as_u64)
        .filter(|&b| b > 0);
    let mut thinking_enabled = false;
    let mut thinking_payload: Option<Value> = None;
    let mut output_config_payload: Option<Value> = None;
    if let Some(budget) = explicit_budget {
        let budget = budget.max(1024);
        if max_tokens <= budget {
            max_tokens = budget.saturating_add(4096);
        }
        thinking_payload = Some(json!({
            "type": "enabled",
            "budget_tokens": budget,
        }));
        thinking_enabled = true;
    } else if let Some(reasoning) = value.reasoning.as_ref() {
        let effort = anthropic_reasoning_effort(reasoning)?;
        if supports_adaptive_thinking(&value.request.model) {
            thinking_payload = Some(json!({"type": "adaptive"}));
            output_config_payload = Some(json!({"effort": effort}));
        } else {
            let budget = effort_to_budget_tokens(effort);
            if max_tokens <= budget {
                max_tokens = budget.saturating_add(4096);
            }
            thinking_payload = Some(json!({
                "type": "enabled",
                "budget_tokens": budget,
            }));
        }
        thinking_enabled = true;
    }
    let mut payload = json!({
        "model": value.request.model,
        "max_tokens": max_tokens,
        "messages": messages,
    });
    if stream {
        payload["stream"] = Value::Bool(true);
    }
    if !thinking_enabled && let Some(temperature) = value.request.temperature {
        payload["temperature"] = json!(temperature);
    }
    if let Some(thinking) = thinking_payload {
        payload["thinking"] = thinking;
    }
    if let Some(output_config) = output_config_payload {
        payload["output_config"] = output_config;
    }
    let system_messages: Vec<&str> = value
        .request
        .messages
        .iter()
        .filter(|message| {
            message.role == AgentRole::System
                && !is_trailing_context_message(message)
                && !message.content.is_empty()
        })
        .map(|message| message.content.as_str())
        .collect();
    if !system_messages.is_empty() {
        if cache_policy.is_some_and(|p| p.anthropic_ephemeral_breakpoints) {
            let last_idx = system_messages.len() - 1;
            let blocks: Vec<Value> = system_messages
                .into_iter()
                .enumerate()
                .map(|(idx, text)| {
                    if idx == last_idx {
                        json!({
                            "type": "text",
                            "text": text,
                            "cache_control": {"type": "ephemeral"},
                        })
                    } else {
                        json!({
                            "type": "text",
                            "text": text,
                        })
                    }
                })
                .collect();
            payload["system"] = Value::Array(blocks);
        } else {
            payload["system"] = Value::String(system_messages.join("\n\n"));
        }
    }
    if !value.tools.is_empty() {
        let mut tools = value.tools;
        if cache_policy.is_some_and(|p| p.deterministic_tool_order) {
            tools.sort_by(|a, b| a.name.cmp(&b.name));
        }
        let ephemeral_tools = cache_policy.is_some_and(|p| p.anthropic_ephemeral_breakpoints);
        let last_idx = tools.len() - 1;
        payload["tools"] = Value::Array(
            tools
                .into_iter()
                .enumerate()
                .map(|(idx, tool)| {
                    let mut entry = json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.input_schema,
                    });
                    if ephemeral_tools && idx == last_idx {
                        entry["cache_control"] = json!({"type": "ephemeral"});
                    }
                    entry
                })
                .collect(),
        );
    }
    Ok(payload)
}

fn anthropic_reasoning_effort(reasoning: &Value) -> Result<&str, ProtocolError> {
    match reasoning.as_str().map(str::trim) {
        Some(value @ ("low" | "medium" | "high" | "max")) => Ok(value),
        Some("xhigh") => Ok("max"),
        _ => Err(invalid_request(
            "Anthropic reasoning must be low, medium, high, xhigh, or max",
        )),
    }
}

fn assistant_tool_calls(message: &AgentMessage) -> Result<Vec<AgentToolCall>, ProtocolError> {
    let Some(metadata) = message.metadata.as_ref() else {
        return Ok(Vec::new());
    };
    let Some(calls) = metadata.get("tool_calls") else {
        return Ok(Vec::new());
    };
    serde_json::from_value(calls.clone())
        .map_err(|error| invalid_request(format!("assistant tool_calls are malformed: {error}")))
}

fn validate_tool_call(
    call: &AgentToolCall,
    tool_uses: &mut BTreeSet<String>,
) -> Result<(), ProtocolError> {
    if call.call_id.trim().is_empty() || call.name.trim().is_empty() {
        return Err(invalid_request(
            "tool_use call_id and name must both be non-empty",
        ));
    }
    if !call.input.is_object() {
        return Err(invalid_request(format!(
            "tool_use `{}` input must be an object",
            call.call_id
        )));
    }
    if !tool_uses.insert(call.call_id.clone()) {
        return Err(invalid_request(format!(
            "duplicate tool_use id `{}`",
            call.call_id
        )));
    }
    Ok(())
}

fn tool_result_metadata(message: &AgentMessage) -> Result<AgentToolResultMetadata, ProtocolError> {
    let metadata = message
        .metadata
        .as_ref()
        .ok_or_else(|| invalid_request("tool_result is missing metadata"))?;
    let metadata: AgentToolResultMetadata = serde_json::from_value(metadata.clone())
        .map_err(|error| invalid_request(format!("tool_result metadata is malformed: {error}")))?;
    if metadata.call_id.trim().is_empty() {
        return Err(invalid_request("tool_result call_id must be non-empty"));
    }
    Ok(metadata)
}

fn parse_messages_response(body: Value) -> Result<AgentModelGenerateResult, ProtocolError> {
    let content = body
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            error(
                "agent.adapter.invalid_response",
                ProtocolErrorClass::Protocol,
                "response is missing content array",
            )
        })?;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut reasoning_signature = String::new();
    let mut tool_calls = Vec::new();
    let mut tool_call_ids = BTreeSet::new();
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(chunk) = block.get("text").and_then(Value::as_str) {
                    text.push_str(chunk);
                }
            }
            Some("thinking") => {
                if let Some(chunk) = block.get("thinking").and_then(Value::as_str) {
                    reasoning.push_str(chunk);
                }
                if let Some(sig) = block.get("signature").and_then(Value::as_str)
                    && !sig.is_empty()
                {
                    sig.clone_into(&mut reasoning_signature);
                }
            }
            Some("tool_use") => {
                let call_id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        error(
                            "agent.adapter.invalid_response",
                            ProtocolErrorClass::Protocol,
                            "tool_use block is missing a non-empty id",
                        )
                    })?
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        error(
                            "agent.adapter.invalid_response",
                            ProtocolErrorClass::Protocol,
                            "tool_use block is missing a non-empty name",
                        )
                    })?
                    .to_string();
                if !tool_call_ids.insert(call_id.clone()) {
                    return Err(error(
                        "agent.adapter.invalid_response",
                        ProtocolErrorClass::Protocol,
                        "tool_use response ids must be unique",
                    ));
                }
                let input = block
                    .get("input")
                    .filter(|value| value.is_object())
                    .cloned()
                    .ok_or_else(|| {
                        error(
                            "agent.adapter.invalid_response",
                            ProtocolErrorClass::Protocol,
                            "tool_use block input must be an object",
                        )
                    })?;
                tool_calls.push(AgentToolCall {
                    call_id,
                    name,
                    input,
                });
            }
            _ => {}
        }
    }
    if text.is_empty() && tool_calls.is_empty() {
        return Err(error(
            "agent.adapter.invalid_response",
            ProtocolErrorClass::Protocol,
            "response contains neither text nor tool_use blocks",
        ));
    }
    let stop_reason = match body.get("stop_reason").and_then(Value::as_str) {
        Some("tool_use") => AgentModelStopReason::ToolCalls,
        Some("max_tokens") => AgentModelStopReason::Length,
        Some("end_turn") | None => {
            if tool_calls.is_empty() {
                AgentModelStopReason::Stop
            } else {
                AgentModelStopReason::ToolCalls
            }
        }
        Some(_) => AgentModelStopReason::Other,
    };
    let input_tokens = body
        .pointer("/usage/input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = body
        .pointer("/usage/output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_tokens = body
        .pointer("/usage/cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation_tokens = body
        .pointer("/usage/cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut message = AgentMessage::assistant(text);
    if !reasoning_signature.is_empty() {
        message.metadata = Some(json!({"reasoning_signature": reasoning_signature}));
    }
    Ok(AgentModelGenerateResult {
        message,
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
        stop_reason,
        tool_calls,
        usage: AgentUsage::with_cache(
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
        ),
        cost_microunits: 0,
        raw: Some(body),
        output_resource: None,
    })
}

#[derive(Clone, Debug)]
enum AnthropicBlockState {
    Text,
    Thinking,
    ToolUse {
        id: String,
        name: String,
        partial_json: String,
    },
    Other,
}

#[derive(Default)]
struct AnthropicSseAccumulator {
    sequence: u64,
    text: String,
    thinking: String,
    thinking_signature: String,
    blocks: BTreeMap<usize, AnthropicBlockState>,
    tool_calls: Vec<AgentToolCall>,
    tool_call_ids: BTreeSet<String>,
    stop_reason: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
}

impl AnthropicSseAccumulator {
    fn next_seq(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    fn push_data(
        &mut self,
        event_hint: Option<&str>,
        data: &str,
        sink: &dyn Fn(ModelStreamEvent),
    ) -> Result<bool, ProtocolError> {
        if data.is_empty() || data == "[DONE]" {
            return Ok(data == "[DONE]");
        }
        let value: Value = serde_json::from_str(data).map_err(|_| {
            error(
                "agent.adapter.invalid_stream",
                ProtocolErrorClass::Protocol,
                "anthropic stream event is not valid JSON",
            )
        })?;
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .or(event_hint)
            .unwrap_or_default();

        match event_type {
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    self.input_tokens = usage
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(self.input_tokens);
                    self.cache_read_tokens = usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(self.cache_read_tokens);
                    self.cache_creation_tokens = usage
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(self.cache_creation_tokens);
                }
            }
            "content_block_start" => {
                let idx = block_index(&value);
                let block = value.get("content_block").unwrap_or(&Value::Null);
                let state = match block.get("type").and_then(Value::as_str) {
                    Some("text") => AnthropicBlockState::Text,
                    Some("thinking") => {
                        if let Some(sig) = block.get("signature").and_then(Value::as_str)
                            && !sig.is_empty()
                        {
                            self.thinking_signature.push_str(sig);
                        }
                        AnthropicBlockState::Thinking
                    }
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        AnthropicBlockState::ToolUse {
                            id,
                            name,
                            partial_json: String::new(),
                        }
                    }
                    _ => AnthropicBlockState::Other,
                };
                self.blocks.insert(idx, state);
            }
            "content_block_delta" => {
                let idx = block_index(&value);
                let delta = value.get("delta").unwrap_or(&Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(chunk) = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.text.push_str(chunk);
                            let seq = self.next_seq();
                            sink(ModelStreamEvent::MessageDelta {
                                sequence: seq,
                                text: chunk.to_owned(),
                            });
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(chunk) = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.thinking.push_str(chunk);
                            let seq = self.next_seq();
                            sink(ModelStreamEvent::ReasoningDelta {
                                sequence: seq,
                                text: chunk.to_owned(),
                            });
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(sig) = delta.get("signature").and_then(Value::as_str)
                            && !sig.is_empty()
                        {
                            self.thinking_signature.push_str(sig);
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            if let Some(AnthropicBlockState::ToolUse { partial_json, .. }) =
                                self.blocks.get_mut(&idx)
                            {
                                partial_json.push_str(partial);
                            }
                            let seq = self.next_seq();
                            sink(ModelStreamEvent::ToolCallDelta {
                                sequence: seq,
                                value: delta.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let idx = block_index(&value);
                if let Some(AnthropicBlockState::ToolUse {
                    id,
                    name,
                    partial_json,
                }) = self.blocks.remove(&idx)
                {
                    if id.trim().is_empty() || name.trim().is_empty() {
                        return Err(error(
                            "agent.adapter.invalid_stream",
                            ProtocolErrorClass::Protocol,
                            "streamed tool_use block is missing id or name",
                        ));
                    }
                    if !self.tool_call_ids.insert(id.clone()) {
                        return Err(error(
                            "agent.adapter.invalid_stream",
                            ProtocolErrorClass::Protocol,
                            "streamed tool_use ids must be unique",
                        ));
                    }
                    let trimmed = partial_json.trim();
                    let input: Value = if trimmed.is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(trimmed).map_err(|_| {
                            error(
                                "agent.adapter.invalid_stream",
                                ProtocolErrorClass::Protocol,
                                "streamed tool_use partial_json is invalid JSON",
                            )
                        })?
                    };
                    if !input.is_object() {
                        return Err(error(
                            "agent.adapter.invalid_stream",
                            ProtocolErrorClass::Protocol,
                            "streamed tool_use input must be an object",
                        ));
                    }
                    self.tool_calls.push(AgentToolCall {
                        call_id: id,
                        name,
                        input,
                    });
                }
            }
            "message_delta" => {
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(out) = value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    self.output_tokens = out;
                }
            }
            "message_stop" => {
                return Ok(true);
            }
            "error" => {
                let msg = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("anthropic stream returned error");
                let err = error(
                    "agent.adapter.stream_error",
                    ProtocolErrorClass::Protocol,
                    msg,
                );
                let seq = self.next_seq();
                sink(ModelStreamEvent::Failed {
                    sequence: seq,
                    error: err.clone(),
                });
                return Err(err);
            }
            _ => {}
        }
        Ok(false)
    }

    fn finish(
        mut self,
        sink: &dyn Fn(ModelStreamEvent),
    ) -> Result<AgentModelGenerateResult, ProtocolError> {
        let thinking = std::mem::take(&mut self.thinking);
        let reasoning = (!thinking.is_empty()).then_some(thinking);
        let text = std::mem::take(&mut self.text);
        if text.is_empty() && self.tool_calls.is_empty() && reasoning.is_none() {
            return Err(error(
                "agent.adapter.invalid_stream",
                ProtocolErrorClass::Protocol,
                "anthropic stream ended without text or tool_use blocks",
            ));
        }
        let stop_reason = match self.stop_reason.as_deref() {
            Some("tool_use") => AgentModelStopReason::ToolCalls,
            Some("max_tokens") => AgentModelStopReason::Length,
            Some("end_turn") | None => {
                if self.tool_calls.is_empty() {
                    AgentModelStopReason::Stop
                } else {
                    AgentModelStopReason::ToolCalls
                }
            }
            Some(_) => AgentModelStopReason::Other,
        };
        let usage = AgentUsage::with_cache(
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_creation_tokens,
        );
        let usage_seq = self.next_seq();
        sink(ModelStreamEvent::Usage {
            sequence: usage_seq,
            value: usage.clone(),
        });
        let tool_calls = std::mem::take(&mut self.tool_calls);
        let mut message = AgentMessage::assistant(text);
        let sig = std::mem::take(&mut self.thinking_signature);
        if !sig.is_empty() {
            message.metadata = Some(json!({"reasoning_signature": sig}));
        }
        let result = AgentModelGenerateResult {
            message,
            reasoning: reasoning.clone(),
            stop_reason: stop_reason.clone(),
            tool_calls: tool_calls.clone(),
            usage: usage.clone(),
            cost_microunits: 0,
            raw: None,
            output_resource: None,
        };
        let done_seq = self.next_seq();
        sink(ModelStreamEvent::Completed {
            sequence: done_seq,
            result: Box::new(AgentModelStreamResult {
                stream: mutsuki_agent_sdk::stream_resource_ref(
                    "mutsuki.agent.adapter.anthropic",
                    format!("stream-{done_seq}"),
                ),
                message: result.message.clone(),
                reasoning,
                stop_reason,
                tool_calls,
                usage,
                cost_microunits: 0,
            }),
        });
        Ok(result)
    }
}

fn block_index(event: &Value) -> usize {
    event
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .unwrap_or(0)
}

fn supports_adaptive_thinking(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.contains("-4-6") || lower.contains("-4.6") || lower.contains("claude-4-6")
}

fn effort_to_budget_tokens(effort: &str) -> u64 {
    match effort {
        "low" => 2_048,
        "high" => 16_384,
        "max" => 32_768,
        // "medium" and anything unknown.
        _ => 8_192,
    }
}

fn apply_rolling_message_cache_breakpoint(messages: &mut [Value]) {
    let Some(last_msg) = messages.last_mut() else {
        return;
    };
    let Some(obj) = last_msg.as_object_mut() else {
        return;
    };
    match obj.get_mut("content") {
        Some(Value::Array(blocks)) => {
            if let Some(last_block) = blocks.last_mut().and_then(Value::as_object_mut) {
                last_block.insert("cache_control".into(), json!({"type": "ephemeral"}));
            }
        }
        Some(Value::String(text)) if !text.is_empty() => {
            let owned = text.clone();
            obj.insert(
                "content".into(),
                json!([{
                    "type": "text",
                    "text": owned,
                    "cache_control": {"type": "ephemeral"},
                }]),
            );
        }
        _ => {}
    }
}

fn default_max_tokens(model: &str) -> u64 {
    let lower = model.trim().to_ascii_lowercase();
    let is_claude_3_7 = lower.contains("claude-3-7") || lower.contains("claude-3.7");
    let is_claude_4_plus = lower.contains("claude-4")
        || lower.contains("sonnet-4")
        || lower.contains("opus-4")
        || lower.contains("haiku-4");
    if is_claude_3_7 || is_claude_4_plus {
        DEFAULT_MAX_TOKENS_EXTENDED
    } else {
        DEFAULT_MAX_TOKENS_STANDARD
    }
}

fn push_anthropic_user_message(messages: &mut Vec<Value>, incoming: Value) {
    let should_merge = messages
        .last()
        .and_then(|msg| msg.get("role"))
        .and_then(Value::as_str)
        == Some("user");
    if !should_merge {
        messages.push(incoming);
        return;
    }
    let Some(last) = messages.last_mut() else {
        messages.push(incoming);
        return;
    };
    let mut blocks = anthropic_content_blocks(last.get("content"));
    blocks.extend(anthropic_content_blocks(incoming.get("content")));
    last["content"] = Value::Array(blocks);
}

fn anthropic_content_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(text)) if !text.is_empty() => {
            vec![json!({"type": "text", "text": text})]
        }
        _ => Vec::new(),
    }
}

fn retryable_status(status: u16) -> bool {
    status == 429 || (500..600).contains(&status)
}

fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    if let Some(ms_raw) = headers
        .get("retry-after-ms")
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Ok(ms) = ms_raw.parse::<u64>()
    {
        return Some(ms.min(MAX_RETRY_DELAY_MS));
    }
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(seconds.saturating_mul(1_000).min(MAX_RETRY_DELAY_MS));
    }
    parse_http_date_delta_ms(raw).map(|ms| ms.min(MAX_RETRY_DELAY_MS))
}

fn parse_http_date_delta_ms(raw: &str) -> Option<u64> {
    let after_comma = raw.split_once(',').map_or(raw, |(_, rest)| rest).trim();
    let mut parts = after_comma.split_whitespace();
    let day: i64 = parts.next()?.parse().ok()?;
    let month: i64 = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let mut hms = time.split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let minute: i64 = hms.next()?.parse().ok()?;
    let second: i64 = hms.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second;
    let target_unix_secs = u64::try_from(secs).ok()?;
    let now_unix_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(
        target_unix_secs
            .saturating_sub(now_unix_secs)
            .saturating_mul(1_000),
    )
}

fn compute_retry_delay(attempt: u64, base_delay_ms: u64, retry_after_ms: Option<u64>) -> Duration {
    if let Some(ms) = retry_after_ms {
        return Duration::from_millis(ms.min(MAX_RETRY_DELAY_MS));
    }
    if base_delay_ms == 0 {
        return Duration::ZERO;
    }
    let shift = u32::try_from(attempt).unwrap_or(u32::MAX).min(16);
    let multiplier = 1_u64.checked_shl(shift).unwrap_or(u64::MAX);
    let delay_ms = base_delay_ms
        .saturating_mul(multiplier)
        .min(MAX_RETRY_DELAY_MS);
    Duration::from_millis(delay_ms)
}

fn compute_retry_delay_with_jitter(
    attempt: u64,
    base_delay_ms: u64,
    retry_after_ms: Option<u64>,
) -> Duration {
    let base = compute_retry_delay(attempt, base_delay_ms, retry_after_ms);
    if retry_after_ms.is_some() || base.is_zero() {
        return base;
    }
    let ceiling_ms = u64::try_from(base.as_millis()).unwrap_or(MAX_RETRY_DELAY_MS);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0_u64, |d| u64::from(d.subsec_nanos()));
    let half = ceiling_ms / 2;
    let jitter_span = (ceiling_ms - half).max(1);
    let jittered = half.saturating_add(nanos.wrapping_add(attempt) % jitter_span);
    Duration::from_millis(jittered.min(MAX_RETRY_DELAY_MS))
}

async fn http_error_from_response(response: reqwest::Response) -> ProtocolError {
    let status = response.status().as_u16();
    let retry_after_ms = parse_retry_after_ms(response.headers());
    let body_text = response.text().await.unwrap_or_default();
    let mut err = status_error_with_body(status, &body_text);
    err.retry_after_ms = retry_after_ms;
    err
}

fn summarize_error_body(raw_body: &str) -> Option<String> {
    let trimmed = raw_body.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(json) = serde_json::from_str::<Value>(trimmed) {
        let code = json
            .pointer("/error/type")
            .or_else(|| json.pointer("/error/code"))
            .or_else(|| json.get("code"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let msg = json
            .pointer("/error/message")
            .or_else(|| json.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let formatted = match (code, msg) {
            (Some(c), Some(m)) => format!("{c}: {m}"),
            (None, Some(m)) => m.to_owned(),
            (Some(c), None) => c.to_owned(),
            (None, None) => trimmed.to_owned(),
        };
        return Some(truncate_utf8(&formatted, MAX_ERROR_BODY_CHARS));
    }
    Some(truncate_utf8(trimmed, MAX_ERROR_BODY_CHARS))
}

fn truncate_utf8(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn status_error_with_body(status: u16, body: &str) -> ProtocolError {
    let mut err = status_error(status);
    if let Some(detail) = summarize_error_body(body) {
        err.message = format!("{}: {detail}", err.message);
    }
    err
}

fn error(code: &str, class: ProtocolErrorClass, message: &str) -> ProtocolError {
    ProtocolError {
        code: code.into(),
        class,
        message: message.into(),
        retry_after_ms: None,
    }
}

fn invalid_request(message: impl Into<String>) -> ProtocolError {
    let message = message.into();
    error(
        "agent.adapter.invalid_request",
        ProtocolErrorClass::Protocol,
        &message,
    )
}

fn transport_error(err: &reqwest::Error) -> ProtocolError {
    let class = if err.is_timeout() {
        ProtocolErrorClass::Timeout
    } else {
        ProtocolErrorClass::Retryable
    };
    error(
        "agent.adapter.transport",
        class,
        if err.is_timeout() {
            "model request timed out"
        } else {
            "model transport failed"
        },
    )
}

fn status_error(status: u16) -> ProtocolError {
    let class = if status == 429 {
        ProtocolErrorClass::RateLimited
    } else if (500..600).contains(&status) {
        ProtocolErrorClass::Retryable
    } else if status == 401 || status == 403 {
        ProtocolErrorClass::Authentication
    } else {
        ProtocolErrorClass::NonRetryable
    };
    error(
        "agent.adapter.http_status",
        class,
        &format!("anthropic messages endpoint returned HTTP {status}"),
    )
}

fn anthropic_user_message_payload(message: &AgentMessage) -> Result<Value, ProtocolError> {
    if message.parts.is_empty() {
        return Ok(json!({
            "role": "user",
            "content": message.content,
        }));
    }
    let mut content = Vec::new();
    if !message.content.is_empty() {
        content.push(json!({"type": "text", "text": message.content}));
    }
    for part in &message.parts {
        match part {
            AgentContentPart::Text { text } => {
                content.push(json!({"type": "text", "text": text}));
            }
            AgentContentPart::Image {
                resource,
                mime_type,
                ..
            } => {
                let Some(bytes) = read_resource_bytes(resource, MAX_INLINE_MEDIA_BYTES)? else {
                    return Err(invalid_request(format!(
                        "anthropic image resource `{}` must be file-backed",
                        resource.ref_id.as_str()
                    )));
                };
                content.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": mime_type,
                        "data": encode_base64(&bytes),
                    }
                }));
            }
            AgentContentPart::RemoteUrl { url, .. } => {
                content.push(json!({
                    "type": "image",
                    "source": {
                        "type": "url",
                        "url": url,
                    }
                }));
            }
            AgentContentPart::Document {
                resource,
                mime_type,
                filename,
                ..
            } => {
                let mut block = if mime_type.eq_ignore_ascii_case("application/pdf") {
                    let Some(bytes) = read_resource_bytes(resource, MAX_INLINE_MEDIA_BYTES)? else {
                        return Err(invalid_request(format!(
                            "anthropic pdf resource `{}` must be file-backed",
                            resource.ref_id.as_str()
                        )));
                    };
                    json!({
                        "type": "document",
                        "source": {
                            "type": "base64",
                            "media_type": "application/pdf",
                            "data": encode_base64(&bytes),
                        }
                    })
                } else if is_text_document_mime(mime_type) {
                    let Some(text) =
                        decode_utf8_document_text(resource, MAX_INLINE_TEXT_DOCUMENT_BYTES)?
                    else {
                        return Err(invalid_request(format!(
                            "anthropic text document resource `{}` must be file-backed",
                            resource.ref_id.as_str()
                        )));
                    };
                    json!({
                        "type": "document",
                        "source": {
                            "type": "text",
                            "media_type": "text/plain",
                            "data": text,
                        }
                    })
                } else {
                    return Err(invalid_request(format!(
                        "anthropic adapter does not support document mime type `{mime_type}`"
                    )));
                };
                if let Some(title) = filename.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                    block["title"] = Value::String(title.to_owned());
                }
                content.push(block);
            }
            AgentContentPart::Audio { .. } => {
                return Err(invalid_request(
                    "anthropic adapter does not support audio input parts",
                ));
            }
        }
    }
    Ok(json!({
        "role": "user",
        "content": content,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mutsuki_agent_adapter_api::{CredentialFuture, CredentialValue};
    use mutsuki_agent_contracts::{AgentToolDescriptor, CredentialRef, ToolSideEffect};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    struct StaticCredentials;

    impl CredentialBroker for StaticCredentials {
        fn resolve(&self, _credential: CredentialRef) -> CredentialFuture {
            Box::pin(async { CredentialValue::new("sk-ant-test-key") })
        }
    }

    fn model_request(messages: Vec<AgentMessage>) -> ModelGenerateRequest {
        ModelGenerateRequest {
            request: mutsuki_agent_contracts::AgentModelGenerateRequest {
                model: DEFAULT_MODEL.into(),
                messages,
                temperature: None,
                max_output_tokens: Some(256),
                provider_hint: None,
                metadata: None,
                result_protocol_id: None,
                result_context: None,
                session_id: None,
                turn_id: None,
                tools: Vec::new(),
                tools_explicit: false,
                cache_policy: None,
            },
            tools: Vec::new(),
            structured_output: None,
            reasoning: None,
        }
    }

    fn write_tool_descriptor() -> AgentToolDescriptor {
        let mut tool = AgentToolDescriptor::new(
            "computer.fs.write",
            "mutsuki.agent.computer.fs.write@1",
            "write a workspace file",
        );
        tool.side_effect = ToolSideEffect::WorkspaceWrite;
        tool.input_schema = json!({"type": "object"});
        tool
    }

    fn read_json_request(stream: &mut TcpStream) -> Value {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let count = stream.read(&mut chunk).unwrap();
            assert!(count > 0, "client closed before completing request body");
            bytes.extend_from_slice(&chunk[..count]);
            let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(str::trim)
                .and_then(|value| value.parse::<usize>().ok())
                .expect("request declares content-length");
            let body_start = header_end + 4;
            if bytes.len() >= body_start + content_length {
                return serde_json::from_slice(&bytes[body_start..body_start + content_length])
                    .unwrap();
            }
        }
    }

    fn write_json_response(stream: &mut TcpStream, payload: &str) {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
        .unwrap();
    }

    #[test]
    fn resolve_endpoint_prefers_override_over_default() {
        assert_eq!(
            resolve_endpoint(Some("https://example.test/v1")),
            "https://example.test/v1"
        );
        assert_eq!(resolve_endpoint(Some("  ")), DEFAULT_ENDPOINT);
        assert_eq!(resolve_endpoint(None), DEFAULT_ENDPOINT);
    }

    #[test]
    fn reasoning_selects_budget_or_adaptive_thinking_by_model() {
        let mut request = model_request(vec![AgentMessage::user("think carefully")]);
        request.reasoning = Some(json!("high"));
        let payload = messages_payload(request).unwrap();
        assert_eq!(
            payload["thinking"],
            json!({"type": "enabled", "budget_tokens": 16_384})
        );
        assert!(payload["max_tokens"].as_u64().unwrap() > 16_384);

        let mut adaptive = model_request(vec![AgentMessage::user("think carefully")]);
        adaptive.request.model = "claude-sonnet-4-6".into();
        adaptive.reasoning = Some(json!("xhigh"));
        let adaptive_payload = messages_payload(adaptive).unwrap();
        assert_eq!(adaptive_payload["thinking"], json!({"type": "adaptive"}));
        assert_eq!(adaptive_payload["output_config"]["effort"], "max");

        let mut explicit = model_request(vec![AgentMessage::user("think budget")]);
        explicit.request.model = "claude-sonnet-4-6".into();
        explicit.request.metadata = Some(json!({"thinking_budget_tokens": 4096}));
        let explicit_payload = messages_payload(explicit).unwrap();
        assert_eq!(
            explicit_payload["thinking"],
            json!({"type": "enabled", "budget_tokens": 4096})
        );
    }

    #[test]
    fn tool_loop_messages_preserve_parallel_results_and_errors() {
        let calls = vec![
            AgentToolCall {
                call_id: "toolu_1".into(),
                name: "computer.fs.read".into(),
                input: json!({"path": "README.md"}),
            },
            AgentToolCall {
                call_id: "toolu_2".into(),
                name: "computer.fs.write".into(),
                input: json!({"path": "README.md", "content": "hello"}),
            },
        ];
        let mut assistant = AgentMessage::assistant("checking workspace");
        assistant.metadata = Some(json!({"tool_calls": calls}));
        let read_result = AgentMessage {
            role: AgentRole::Tool,
            content: json!({"kind": "read", "content": "hello"}).to_string(),
            name: Some("computer.fs.read".into()),
            metadata: Some(
                serde_json::to_value(AgentToolResultMetadata {
                    call_id: "toolu_1".into(),
                    output_ref: None,
                    is_error: false,
                    error: None,
                })
                .unwrap(),
            ),
            parts: Vec::new(),
        };
        let write_error = mutsuki_agent_contracts::AgentError::new(
            "computer.fs.denied",
            "workspace write was denied",
        );
        let write_result = AgentMessage {
            role: AgentRole::Tool,
            content: serde_json::to_string(&write_error).unwrap(),
            name: Some("computer.fs.write".into()),
            metadata: Some(
                serde_json::to_value(AgentToolResultMetadata {
                    call_id: "toolu_2".into(),
                    output_ref: None,
                    is_error: true,
                    error: Some(write_error),
                })
                .unwrap(),
            ),
            parts: Vec::new(),
        };
        let payload = messages_payload(ModelGenerateRequest {
            request: mutsuki_agent_contracts::AgentModelGenerateRequest {
                model: DEFAULT_MODEL.into(),
                messages: vec![
                    AgentMessage::user("read and write it"),
                    assistant,
                    read_result,
                    write_result,
                ],
                temperature: None,
                max_output_tokens: Some(256),
                provider_hint: None,
                metadata: None,
                result_protocol_id: None,
                result_context: None,
                session_id: None,
                turn_id: None,
                tools: Vec::new(),
                tools_explicit: false,
                cache_policy: None,
            },
            tools: Vec::new(),
            structured_output: None,
            reasoning: None,
        })
        .unwrap();
        assert_eq!(payload["messages"][1]["content"][0]["type"], "text");
        assert_eq!(payload["messages"][1]["content"][1]["type"], "tool_use");
        assert_eq!(payload["messages"][1]["content"][1]["id"], "toolu_1");
        assert_eq!(payload["messages"][1]["content"][2]["id"], "toolu_2");
        assert_eq!(payload["messages"].as_array().unwrap().len(), 3);
        assert_eq!(payload["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(
            payload["messages"][2]["content"][0]["tool_use_id"],
            "toolu_1"
        );
        assert_eq!(
            payload["messages"][2]["content"][1]["tool_use_id"],
            "toolu_2"
        );
        assert_eq!(payload["messages"][2]["content"][1]["is_error"], true);
    }

    #[test]
    fn malformed_tool_causality_is_rejected_deterministically() {
        let mut malformed_calls = AgentMessage::assistant("");
        malformed_calls.metadata = Some(json!({"tool_calls": "not-an-array"}));
        let err = messages_payload(model_request(vec![malformed_calls])).unwrap_err();
        assert_eq!(err.code, "agent.adapter.invalid_request");

        let mut duplicate_calls = AgentMessage::assistant("");
        duplicate_calls.metadata = Some(json!({"tool_calls": [
            {"call_id": "same", "name": "one", "input": {}},
            {"call_id": "same", "name": "two", "input": {}}
        ]}));
        let err = messages_payload(model_request(vec![duplicate_calls])).unwrap_err();
        assert_eq!(err.code, "agent.adapter.invalid_request");

        let orphan = AgentMessage {
            role: AgentRole::Tool,
            content: "orphan".into(),
            name: Some("tool".into()),
            metadata: Some(json!({"call_id": "missing"})),
            parts: Vec::new(),
        };
        let err = messages_payload(model_request(vec![orphan])).unwrap_err();
        assert_eq!(err.code, "agent.adapter.invalid_request");

        let mut missing_result = AgentMessage::assistant("");
        missing_result.metadata = Some(json!({"tool_calls": [
            {"call_id": "toolu_1", "name": "read", "input": {}}
        ]}));
        let err = messages_payload(model_request(vec![missing_result])).unwrap_err();
        assert_eq!(err.code, "agent.adapter.invalid_request");
    }

    #[test]
    fn malformed_tool_use_response_is_rejected() {
        for body in [
            json!({"content": [{"type": "tool_use", "id": "", "name": "read", "input": {}}]}),
            json!({"content": [{"type": "tool_use", "id": "call", "name": "", "input": {}}]}),
            json!({"content": [{"type": "tool_use", "id": "call", "name": "read", "input": []}]}),
            json!({"content": [
                {"type": "tool_use", "id": "call", "name": "read", "input": {}},
                {"type": "tool_use", "id": "call", "name": "write", "input": {}}
            ]}),
        ] {
            let err = parse_messages_response(body).unwrap_err();
            assert_eq!(err.code, "agent.adapter.invalid_response");
        }
    }

    #[test]
    fn loopback_messages_generate_parses_text_and_tool_use() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 16_384];
            let n = stream.read(&mut bytes).unwrap();
            let request = String::from_utf8_lossy(&bytes[..n]);
            assert!(request.contains("x-api-key"));
            assert!(request.contains("anthropic-version"));
            assert!(request.contains("\"tools\""));
            let payload = r#"{"content":[{"type":"text","text":"anthropic hello"},{"type":"tool_use","id":"toolu_1","name":"native.coding.fix","input":{"prompt":"fix"}}],"stop_reason":"tool_use","usage":{"input_tokens":4,"output_tokens":6}}"#;
            let body = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            stream.write_all(body.as_bytes()).unwrap();
        });

        let adapter = AnthropicMessagesAdapter::new(
            AnthropicMessagesAdapter::default_descriptor(),
            Arc::new(StaticCredentials),
        )
        .unwrap();
        let provider = provider_descriptor(
            "anthropic-console",
            &format!("http://{address}"),
            CredentialRef {
                credential_id: "cred".into(),
                revision: 1,
            },
            DEFAULT_MODEL,
        );
        let mut tool = AgentToolDescriptor::new(
            "native.coding.fix",
            "mutsuki.agent.tool.native.coding.fix@1",
            "fix",
        );
        tool.side_effect = ToolSideEffect::WorkspaceWrite;
        tool.input_schema = json!({"type":"object"});
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(adapter.generate(
                provider,
                ModelGenerateRequest {
                    request: mutsuki_agent_contracts::AgentModelGenerateRequest {
                        model: DEFAULT_MODEL.into(),
                        messages: vec![AgentMessage::user("hi")],
                        temperature: None,
                        max_output_tokens: Some(256),
                        provider_hint: None,
                        metadata: None,
                        result_protocol_id: None,
                        result_context: None,
                        session_id: None,
                        turn_id: None,
                        tools: Vec::new(),
                        tools_explicit: false,
                        cache_policy: None,
                    },
                    tools: vec![tool],
                    structured_output: None,
                    reasoning: None,
                },
            ))
            .unwrap();
        assert!(result.message.content.contains("anthropic hello"));
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].name, "native.coding.fix");
        assert_eq!(result.stop_reason, AgentModelStopReason::ToolCalls);
        assert_eq!(result.usage.total_tokens, 10);
        server.join().unwrap();
    }

    #[test]
    fn loopback_tool_round_trip_sends_causal_error_result_then_final_text() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let first_payload = read_json_request(&mut first);
            assert_eq!(first_payload["messages"][0]["role"], "user");
            write_json_response(
                &mut first,
                r#"{"content":[{"type":"tool_use","id":"toolu_write","name":"computer.fs.write","input":{"path":"README.md","content":"hello"}}],"stop_reason":"tool_use","usage":{"input_tokens":4,"output_tokens":6}}"#,
            );

            let (mut second, _) = listener.accept().unwrap();
            let second_payload = read_json_request(&mut second);
            assert_eq!(
                second_payload["messages"][1]["content"][0]["id"],
                "toolu_write"
            );
            assert_eq!(
                second_payload["messages"][2]["content"][0]["tool_use_id"],
                "toolu_write"
            );
            assert_eq!(
                second_payload["messages"][2]["content"][0]["is_error"],
                true
            );
            write_json_response(
                &mut second,
                r#"{"content":[{"type":"text","text":"write was denied; no file changed"}],"stop_reason":"end_turn","usage":{"input_tokens":8,"output_tokens":5}}"#,
            );
        });

        let adapter = AnthropicMessagesAdapter::new(
            AnthropicMessagesAdapter::default_descriptor(),
            Arc::new(StaticCredentials),
        )
        .unwrap();
        let provider = provider_descriptor(
            "anthropic-console",
            &format!("http://{address}"),
            CredentialRef {
                credential_id: "cred".into(),
                revision: 1,
            },
            DEFAULT_MODEL,
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut first_request = model_request(vec![AgentMessage::user("write README")]);
        first_request.tools.push(write_tool_descriptor());
        let first = runtime
            .block_on(adapter.generate(provider.clone(), first_request))
            .unwrap();
        assert_eq!(first.tool_calls.len(), 1);
        let mut assistant = first.message;
        assistant.metadata = Some(json!({"tool_calls": first.tool_calls}));
        let error = mutsuki_agent_contracts::AgentError::new(
            "computer.fs.denied",
            "workspace write was denied",
        );
        let tool_result = AgentMessage {
            role: AgentRole::Tool,
            content: serde_json::to_string(&error).unwrap(),
            name: Some("computer.fs.write".into()),
            metadata: Some(
                serde_json::to_value(AgentToolResultMetadata {
                    call_id: "toolu_write".into(),
                    output_ref: None,
                    is_error: true,
                    error: Some(error),
                })
                .unwrap(),
            ),
            parts: Vec::new(),
        };
        let mut second_request = model_request(vec![
            AgentMessage::user("write README"),
            assistant,
            tool_result,
        ]);
        second_request.tools.push(write_tool_descriptor());
        let final_result = runtime
            .block_on(adapter.generate(provider, second_request))
            .unwrap();
        assert_eq!(final_result.stop_reason, AgentModelStopReason::Stop);
        assert_eq!(
            final_result.message.content,
            "write was denied; no file changed"
        );
        server.join().unwrap();
    }

    #[test]
    fn non_retryable_http_status_is_classified() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 16_384];
            let _bytes_read = stream.read(&mut bytes).unwrap();
            write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let adapter = AnthropicMessagesAdapter::new(
            AnthropicMessagesAdapter::default_descriptor(),
            Arc::new(StaticCredentials),
        )
        .unwrap();
        let mut provider = provider_descriptor(
            "anthropic-console",
            &format!("http://{address}"),
            CredentialRef {
                credential_id: "cred".into(),
                revision: 1,
            },
            DEFAULT_MODEL,
        );
        provider
            .compatibility
            .insert("max_retries".into(), json!(0));
        let err = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(adapter.generate(
                provider,
                ModelGenerateRequest {
                    request: mutsuki_agent_contracts::AgentModelGenerateRequest {
                        model: DEFAULT_MODEL.into(),
                        messages: vec![AgentMessage::user("hi")],
                        temperature: None,
                        max_output_tokens: Some(64),
                        provider_hint: None,
                        metadata: None,
                        result_protocol_id: None,
                        result_context: None,
                        session_id: None,
                        turn_id: None,
                        tools: Vec::new(),
                        tools_explicit: false,
                        cache_policy: None,
                    },
                    tools: Vec::new(),
                    structured_output: None,
                    reasoning: None,
                },
            ))
            .unwrap_err();
        assert_eq!(err.class, ProtocolErrorClass::NonRetryable);
        server.join().unwrap();
    }

    #[test]
    fn preserves_multiple_system_messages_emits_ephemeral_cache_breakpoints_and_parses_cache_usage()
    {
        let mut req = model_request(vec![
            AgentMessage::system("system rules"),
            AgentMessage::system("workspace rules"),
            AgentMessage::user("hello"),
        ]);
        req.request.cache_policy =
            Some(mutsuki_agent_contracts::ContextCachePolicy::harness_default());
        req.tools = vec![
            AgentToolDescriptor::new("z_tool", "test.z@1", "z"),
            AgentToolDescriptor::new("a_tool", "test.a@1", "a"),
        ];

        let payload = messages_payload(req).unwrap();
        let system_blocks = payload["system"].as_array().unwrap();
        assert_eq!(system_blocks.len(), 2);
        assert_eq!(system_blocks[0]["text"], "system rules");
        assert!(system_blocks[0].get("cache_control").is_none());
        assert_eq!(system_blocks[1]["text"], "workspace rules");
        assert_eq!(system_blocks[1]["cache_control"]["type"], "ephemeral");

        let tools = payload["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "a_tool");
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(tools[1]["name"], "z_tool");
        assert_eq!(tools[1]["cache_control"]["type"], "ephemeral");

        let parsed = parse_messages_response(json!({
            "content": [{"type": "text", "text": "cached"}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 100,
                "output_tokens": 25,
                "cache_read_input_tokens": 80,
                "cache_creation_input_tokens": 20
            }
        }))
        .unwrap();
        assert_eq!(parsed.usage.cache_read_tokens, 80);
        assert_eq!(parsed.usage.cache_creation_tokens, 20);
        assert_eq!(parsed.usage.cache_hit_ratio(), Some(0.8));
    }

    #[test]
    fn loopback_messages_stream_with_sink_emits_thinking_text_tool_use_and_cache_usage() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_json_request(&mut stream);
            assert_eq!(req["stream"], true);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let write_chunk = |stream: &mut TcpStream, body: &str| {
                write!(stream, "{:X}\r\n{body}\r\n", body.len()).unwrap();
                stream.flush().unwrap();
            };
            write_chunk(
                &mut stream,
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":40,\"cache_creation_input_tokens\":10}}}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"plan \"}}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\"}}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
            );
            first_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("client must receive text_delta before stream finishes");
            write_chunk(
                &mut stream,
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"echo\"}}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":1}\"}}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":15}}\n\n",
            );
            write_chunk(
                &mut stream,
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            );
            stream.write_all(b"0\r\n\r\n").unwrap();
            stream.flush().unwrap();
        });

        let adapter = AnthropicMessagesAdapter::new(
            AnthropicMessagesAdapter::default_descriptor(),
            Arc::new(StaticCredentials),
        )
        .unwrap();
        let provider = provider_descriptor(
            "anthropic-console",
            &format!("http://{address}"),
            CredentialRef {
                credential_id: "cred".into(),
                revision: 1,
            },
            DEFAULT_MODEL,
        );
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);
        let signaled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signaled_sink = Arc::clone(&signaled);
        let sink: ModelStreamSink = Arc::new(move |event| {
            if matches!(&event, ModelStreamEvent::MessageDelta { text, .. } if text == "hello")
                && !signaled_sink.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = first_tx.send(());
            }
            events_sink.lock().unwrap().push(event);
        });
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(adapter.stream_with_sink(
                provider,
                model_request(vec![AgentMessage::user("hi")]),
                sink,
            ))
            .unwrap();
        assert_eq!(result.message.content, "hello");
        assert_eq!(result.reasoning.as_deref(), Some("plan "));
        assert_eq!(result.stop_reason, AgentModelStopReason::ToolCalls);
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].call_id, "toolu_1");
        assert_eq!(result.tool_calls[0].input, json!({"x": 1}));
        assert_eq!(result.usage.input_tokens, 50);
        assert_eq!(result.usage.output_tokens, 15);
        assert_eq!(result.usage.cache_read_tokens, 40);
        assert_eq!(result.usage.cache_creation_tokens, 10);
        let collected = events.lock().unwrap();
        assert!(
            collected
                .iter()
                .any(|e| matches!(e, ModelStreamEvent::ReasoningDelta { .. }))
        );
        assert!(
            collected
                .iter()
                .any(|e| matches!(e, ModelStreamEvent::MessageDelta { .. }))
        );
        assert!(
            collected
                .iter()
                .any(|e| matches!(e, ModelStreamEvent::Completed { .. }))
        );
        server.join().unwrap();
    }

    #[test]
    fn anthropic_encodes_mmap_image_pdf_and_text_documents_over_http() {
        let dir = std::env::temp_dir().join(format!(
            "mutsuki-anthropic-multimodal-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let png_path = dir.join("sample.png");
        let pdf_path = dir.join("doc.pdf");
        let txt_path = dir.join("note.txt");
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(&pdf_path, b"%PDF-1.4").unwrap();
        std::fs::write(&txt_path, b"hello claude").unwrap();

        let mmap_ref = |ref_id: &str,
                        path: &std::path::Path|
         -> mutsuki_agent_contracts::ResourceRef {
            serde_json::from_value(json!({
                "ref_id": ref_id,
                "resource_id": {"kind_id": "file", "slot_id": ref_id, "generation": 1, "version": 1},
                "semantic": "frozen_value",
                "provider_id": "fs",
                "resource_kind": "file",
                "schema": "bytes",
                "version": 1,
                "generation": 1,
                "access": {
                    "type": "mmap_file",
                    "path": path.to_string_lossy(),
                    "offset": 0,
                    "len": 0,
                    "readonly": true
                },
                "size_hint": null,
                "content_hash": null,
                "lifetime": "persistent",
                "lease": null,
                "seal_state": "sealed"
            }))
            .unwrap()
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_json_request(&mut stream);
            tx.send(body).unwrap();
            let response_body = json!({
                "id": "msg_multimodal",
                "type": "message",
                "role": "assistant",
                "model": DEFAULT_MODEL,
                "content": [{"type": "text", "text": "seen"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 2}
            })
            .to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            stream.write_all(http.as_bytes()).unwrap();
        });

        let adapter = AnthropicMessagesAdapter::new(
            AnthropicMessagesAdapter::default_descriptor(),
            Arc::new(StaticCredentials),
        )
        .unwrap();
        let provider = provider_descriptor(
            "anthropic-console",
            &format!("http://{address}"),
            CredentialRef {
                credential_id: "cred".into(),
                revision: 1,
            },
            DEFAULT_MODEL,
        );

        let mut msg = AgentMessage::user("check all");
        msg.parts = vec![
            AgentContentPart::Image {
                resource: mmap_ref("img-1", &png_path),
                mime_type: "image/png".into(),
                width: None,
                height: None,
                size_bytes: None,
                provenance: None,
            },
            AgentContentPart::Document {
                resource: mmap_ref("doc-pdf", &pdf_path),
                mime_type: "application/pdf".into(),
                filename: Some("doc.pdf".into()),
                size_bytes: None,
                provenance: None,
            },
            AgentContentPart::Document {
                resource: mmap_ref("doc-txt", &txt_path),
                mime_type: "text/plain".into(),
                filename: Some("note.txt".into()),
                size_bytes: None,
                provenance: None,
            },
        ];

        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(adapter.generate(provider, model_request(vec![msg])))
            .unwrap();
        assert_eq!(result.message.content, "seen");

        let sent = rx.recv().unwrap();
        let content = sent["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "iVBORw0KGgo=");
        assert_eq!(content[2]["type"], "document");
        assert_eq!(content[2]["title"], "doc.pdf");
        assert_eq!(content[2]["source"]["type"], "base64");
        assert_eq!(content[2]["source"]["media_type"], "application/pdf");
        assert_eq!(content[2]["source"]["data"], "JVBERi0xLjQ=");
        assert_eq!(content[3]["type"], "document");
        assert_eq!(content[3]["title"], "note.txt");
        assert_eq!(content[3]["source"]["type"], "text");
        assert_eq!(content[3]["source"]["media_type"], "text/plain");
        assert_eq!(content[3]["source"]["data"], "hello claude");

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trailing_context_is_not_hoisted_into_cached_system_and_merges_cleanly() {
        let transcript = vec![
            AgentMessage::user("turn 1"),
            AgentMessage::assistant("answer 1"),
            AgentMessage::user("turn 2"),
        ];
        let injections = vec![
            mutsuki_agent_contracts::ContextInjection::new(
                "stable system rules",
                mutsuki_agent_contracts::ContextProvenance::new("prompt", "prompt", "sys", "1"),
            ),
            mutsuki_agent_contracts::ContextInjection::trailing(
                "volatile status v1",
                mutsuki_agent_contracts::ContextProvenance::new(
                    "provider",
                    "context_provider",
                    "status",
                    "2",
                ),
            ),
        ];
        let projected =
            mutsuki_agent_contracts::apply_injections_to_messages(&injections, &transcript);
        let mut req = model_request(projected);
        req.request.cache_policy =
            Some(mutsuki_agent_contracts::ContextCachePolicy::harness_default());

        let payload_v1 = messages_payload(req).unwrap();
        let system_v1 = payload_v1["system"].as_array().unwrap();
        assert_eq!(system_v1.len(), 1);
        assert_eq!(system_v1[0]["text"], "stable system rules");
        assert_eq!(system_v1[0]["cache_control"]["type"], "ephemeral");

        let msgs = payload_v1["messages"].as_array().unwrap();
        // Alternating user -> assistant -> user (with trailing context merged before user text).
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"], "turn 1");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"], "answer 1");
        assert_eq!(msgs[2]["role"], "user");
        let last_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(last_blocks.len(), 2);
        assert_eq!(last_blocks[0]["text"], "volatile status v1");
        assert_eq!(last_blocks[1]["text"], "turn 2");

        // Changing volatile trailing context must keep top-level `system` and history prefix identical.
        let injections_v2 = vec![
            injections[0].clone(),
            mutsuki_agent_contracts::ContextInjection::trailing(
                "volatile status v2",
                mutsuki_agent_contracts::ContextProvenance::new(
                    "provider",
                    "context_provider",
                    "status",
                    "3",
                ),
            ),
        ];
        let projected_v2 =
            mutsuki_agent_contracts::apply_injections_to_messages(&injections_v2, &transcript);
        let mut req_v2 = model_request(projected_v2);
        req_v2.request.cache_policy =
            Some(mutsuki_agent_contracts::ContextCachePolicy::harness_default());
        let payload_v2 = messages_payload(req_v2).unwrap();
        assert_eq!(payload_v1["system"], payload_v2["system"]);
        assert_eq!(payload_v1["messages"][0], payload_v2["messages"][0]);
        assert_eq!(payload_v1["messages"][1], payload_v2["messages"][1]);
        assert_eq!(
            payload_v2["messages"][2]["content"][0]["text"],
            "volatile status v2"
        );

        // Trailing context after tool_result merges after tool_result inside the same user turn.
        let mut assistant_tool = AgentMessage::assistant("");
        assistant_tool.metadata = Some(json!({
            "tool_calls": [{
                "call_id": "toolu_9",
                "name": "read",
                "input": {}
            }]
        }));
        let tool_res = AgentMessage {
            role: AgentRole::Tool,
            content: "ok".into(),
            name: Some("read".into()),
            metadata: Some(
                serde_json::to_value(AgentToolResultMetadata {
                    call_id: "toolu_9".into(),
                    output_ref: None,
                    is_error: false,
                    error: None,
                })
                .unwrap(),
            ),
            parts: Vec::new(),
        };
        let projected_tool = mutsuki_agent_contracts::apply_injections_to_messages(
            &injections,
            &[AgentMessage::user("go"), assistant_tool, tool_res],
        );
        let payload_tool = messages_payload(model_request(projected_tool)).unwrap();
        assert_eq!(payload_tool["system"], "stable system rules");
        let tool_msgs = payload_tool["messages"].as_array().unwrap();
        assert_eq!(tool_msgs.len(), 3);
        assert_eq!(tool_msgs[2]["role"], "user");
        assert_eq!(tool_msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(tool_msgs[2]["content"][1]["type"], "text");
        assert_eq!(tool_msgs[2]["content"][1]["text"], "volatile status v1");
    }

    #[test]
    fn default_max_tokens_scales_by_model_and_honors_explicit_override() {
        let mut req_claude4 = model_request(vec![AgentMessage::user("hi")]);
        req_claude4.request.model = "claude-sonnet-4-20250514".into();
        req_claude4.request.max_output_tokens = None;
        assert_eq!(messages_payload(req_claude4).unwrap()["max_tokens"], 16_384);

        let mut req_claude37 = model_request(vec![AgentMessage::user("hi")]);
        req_claude37.request.model = "claude-3-7-sonnet-20250219".into();
        req_claude37.request.max_output_tokens = None;
        assert_eq!(
            messages_payload(req_claude37).unwrap()["max_tokens"],
            16_384
        );

        let mut req_other = model_request(vec![AgentMessage::user("hi")]);
        req_other.request.model = "claude-3-5-sonnet-20241022".into();
        req_other.request.max_output_tokens = None;
        assert_eq!(messages_payload(req_other).unwrap()["max_tokens"], 8_192);

        let mut req_explicit = model_request(vec![AgentMessage::user("hi")]);
        req_explicit.request.model = "claude-sonnet-4-20250514".into();
        req_explicit.request.max_output_tokens = Some(512);
        assert_eq!(messages_payload(req_explicit).unwrap()["max_tokens"], 512);
    }

    #[test]
    fn retry_after_parsing_and_backoff_calculation_are_bounded() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(parse_retry_after_ms(&headers), None);

        headers.insert(reqwest::header::RETRY_AFTER, "3".parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), Some(3_000));

        headers.insert(reqwest::header::RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), Some(MAX_RETRY_DELAY_MS));

        headers.insert(
            reqwest::header::RETRY_AFTER,
            "not-a-number".parse().unwrap(),
        );
        assert_eq!(parse_retry_after_ms(&headers), None);

        assert_eq!(
            compute_retry_delay(0, 250, None),
            Duration::from_millis(250)
        );
        assert_eq!(
            compute_retry_delay(1, 250, None),
            Duration::from_millis(500)
        );
        assert_eq!(
            compute_retry_delay(2, 250, None),
            Duration::from_millis(1_000)
        );
        assert_eq!(
            compute_retry_delay(10, 250, None),
            Duration::from_millis(MAX_RETRY_DELAY_MS)
        );
        assert_eq!(compute_retry_delay(0, 0, None), Duration::ZERO);
        assert_eq!(
            compute_retry_delay(0, 250, Some(2_000)),
            Duration::from_millis(2_000)
        );
        assert_eq!(
            compute_retry_delay(0, 250, Some(60_000)),
            Duration::from_millis(MAX_RETRY_DELAY_MS)
        );
    }

    #[test]
    fn loopback_retries_429_with_retry_after_and_propagates_retry_after_on_exhaustion() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let _ = read_json_request(&mut first);
            write!(
                first,
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();

            let (mut second, _) = listener.accept().unwrap();
            let _ = read_json_request(&mut second);
            write_json_response(
                &mut second,
                r#"{"content":[{"type":"text","text":"recovered"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":1}}"#,
            );

            let (mut third, _) = listener.accept().unwrap();
            let _ = read_json_request(&mut third);
            write!(
                third,
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 4\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });

        let adapter = AnthropicMessagesAdapter::new(
            AnthropicMessagesAdapter::default_descriptor(),
            Arc::new(StaticCredentials),
        )
        .unwrap();
        let mut provider = provider_descriptor(
            "anthropic-console",
            &format!("http://{address}"),
            CredentialRef {
                credential_id: "cred".into(),
                revision: 1,
            },
            DEFAULT_MODEL,
        );
        provider
            .compatibility
            .insert("max_retries".into(), json!(1));
        provider
            .compatibility
            .insert("retry_base_delay_ms".into(), json!(0));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let recovered = runtime
            .block_on(adapter.generate(
                provider.clone(),
                model_request(vec![AgentMessage::user("hi")]),
            ))
            .unwrap();
        assert_eq!(recovered.message.content, "recovered");

        provider
            .compatibility
            .insert("max_retries".into(), json!(0));
        let err = runtime
            .block_on(adapter.generate(provider, model_request(vec![AgentMessage::user("hi")])))
            .unwrap_err();
        assert_eq!(err.class, ProtocolErrorClass::RateLimited);
        assert_eq!(err.retry_after_ms, Some(4_000));
        server.join().unwrap();
    }

    #[test]
    fn rolling_cache_breakpoint_thinking_signature_roundtrip_and_error_body() {
        let err = status_error_with_body(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
        );
        assert!(err.message.contains("prompt is too long"));

        let mut assistant = AgentMessage::assistant("let me check");
        assistant.metadata = Some(json!({
            "reasoning_content": "deep thought",
            "reasoning_signature": "sig-abc",
            "tool_calls": [AgentToolCall {
                call_id: "toolu_1".into(),
                name: "read".into(),
                input: json!({}),
            }]
        }));
        let tool_res = AgentMessage {
            role: AgentRole::Tool,
            content: "file content".into(),
            name: Some("read".into()),
            metadata: Some(
                serde_json::to_value(AgentToolResultMetadata {
                    call_id: "toolu_1".into(),
                    output_ref: None,
                    is_error: false,
                    error: None,
                })
                .unwrap(),
            ),
            parts: Vec::new(),
        };
        let mut req = model_request(vec![AgentMessage::user("hi"), assistant, tool_res]);
        req.request.cache_policy = Some(mutsuki_agent_contracts::ContextCachePolicy {
            enabled: true,
            deterministic_tool_order: true,
            anthropic_ephemeral_breakpoints: true,
            cache_key_prefix: None,
        });
        let payload = messages_payload(req).unwrap();
        assert_eq!(payload["messages"][1]["content"][0]["type"], "thinking");
        assert_eq!(payload["messages"][1]["content"][0]["signature"], "sig-abc");
        assert_eq!(
            payload["messages"][2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }
}
