// Pedantic lints below are inherited from the workspace and still fire in this
// package. They are listed explicitly so the remaining debt stays auditable and
// every other pedantic lint keeps failing the build.
#![allow(
    clippy::doc_markdown,
    clippy::ignored_unit_patterns,
    clippy::large_stack_arrays,
    clippy::map_unwrap_or,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::needless_continue,
    clippy::too_many_lines,
    clippy::zero_sized_map_values
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use mutsuki_agent_adapter_api::{
    CredentialBroker, MAX_INLINE_MEDIA_BYTES, MAX_INLINE_TEXT_DOCUMENT_BYTES, ModelAdapterFuture,
    ModelProtocolAdapter, ModelStreamFuture, ModelStreamSink, decode_utf8_document_text,
    encode_base64, image_data_uri, is_text_document_mime, read_resource_bytes,
};
use mutsuki_agent_contracts::{
    AgentContentPart, AgentMessage, AgentModelGenerateResult, AgentModelStopReason,
    AgentModelStreamResult, AgentRole, AgentToolCall, AgentUsage, ModelGenerateRequest,
    ModelProtocolAdapterDescriptor, ModelStreamEvent, ProtocolError, ProtocolErrorClass,
    ProviderInstanceDescriptor,
};
use mutsuki_agent_sdk::{AgentModelGenerateProtocol, orchestration_runner};
use reqwest::{Client, StatusCode, Url};
use serde_json::{Value, json};

use mutsuki_runtime_sdk::contracts::{
    CompletionBatch, EntryCompletion, ExecutionClass, InvocationMode, RunnerBatchCapability,
    RunnerConcurrency, RunnerMode, RunnerResult, RunnerSideEffect, WorkBatch,
};
use mutsuki_runtime_sdk::{AsyncBatchHandler, AsyncCompletionFuture, RunnerContext};

mod media;
mod responses;
pub use media::*;
pub use responses::{
    ADAPTER_ID as RESPONSES_ADAPTER_ID, OpenAiResponsesAdapter, PROTOCOL as RESPONSES_PROTOCOL,
    RUNNER_ID as RESPONSES_RUNNER_ID,
};

pub const ADAPTER_ID: &str = "openai-compatible";
pub const PROTOCOL: &str = "openai.chat-completions";
pub const PLUGIN_ID: &str = "mutsuki.plugin.agent.adapter.openai-compatible";
pub const RUNNER_ID: &str = "mutsuki.agent.adapter.openai-compatible.runner";
pub(crate) const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 250;
pub(crate) const MAX_RETRY_DELAY_MS: u64 = 60_000;
const MAX_ERROR_BODY_CHARS: usize = 2048;

#[derive(Clone)]
pub struct OpenAiCompatibleAdapter {
    descriptor: ModelProtocolAdapterDescriptor,
    credentials: Arc<dyn CredentialBroker>,
    client: Client,
}

impl OpenAiCompatibleAdapter {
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
        install_crypto_provider();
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
            capability: mutsuki_agent_contracts::ModelCapability {
                context_window: 128_000,
                streaming: true,
                images: true,
                tools: true,
                structured_output: true,
                ..mutsuki_agent_contracts::ModelCapability::default()
            },
        }
    }

    async fn resolve_bearer_token(
        &self,
        provider: &ProviderInstanceDescriptor,
        endpoint: &Url,
    ) -> Result<Option<String>, ProtocolError> {
        let loopback = matches!(endpoint.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
        if provider.credential.credential_id.trim().is_empty() && loopback {
            return Ok(None);
        }
        let credential = self
            .credentials
            .resolve(provider.credential.clone())
            .await?;
        Ok(Some(credential.expose_secret().to_owned()))
    }

    async fn send_request(
        &self,
        provider: &ProviderInstanceDescriptor,
        request: ModelGenerateRequest,
        stream: bool,
    ) -> Result<(reqwest::Response, u64), ProtocolError> {
        let endpoint = endpoint(provider)?;
        let token = self.resolve_bearer_token(provider, &endpoint).await?;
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
        let payload = payload_for_endpoint(
            request,
            stream,
            &provider.compatibility,
            endpoint.host_str(),
        )?;
        for attempt in 0..=retries {
            let mut builder = self.client.post(endpoint.clone()).json(&payload);
            if let Some(secret) = token.as_deref() {
                builder = builder.bearer_auth(secret);
            }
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
                Ok(response) if retryable_status(response.status()) && attempt < retries => {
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
        stream: bool,
    ) -> Result<Value, ProtocolError> {
        let (response, _) = self.send_request(&provider, request, stream).await?;
        if stream {
            let text = response.text().await.map_err(|err| transport_error(&err))?;
            return Ok(Value::String(text));
        }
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
            let parsed = parse_response(body)?;
            emit_parsed_to_sink(&parsed, sink.as_ref());
            return Ok(parsed);
        }
        let idle_timeout = Duration::from_millis(timeout_ms);
        let mut accumulator = OpenAiSseAccumulator::default();
        let mut buffer = Vec::new();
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
                if accumulator.push_line(&line, &mut |ev| sink(ev))? {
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
            let _ = accumulator.push_line(&line, &mut |ev| sink(ev))?;
        }

        accumulator.finish(Some(sink.as_ref()))
    }
}

pub(crate) fn install_crypto_provider() {
    mutsuki_agent_sdk::ensure_http_crypto_provider();
}

fn emit_parsed_to_sink(
    parsed: &AgentModelGenerateResult,
    sink: &(dyn Fn(ModelStreamEvent) + Send + Sync),
) {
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
}

impl ModelProtocolAdapter for OpenAiCompatibleAdapter {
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
            let body = adapter.request(provider, request, false).await?;
            parse_response(body)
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

pub struct OpenAiAdapterAsyncHandler {
    descriptor: mutsuki_runtime_sdk::contracts::RunnerDescriptor,
    adapter: Arc<OpenAiCompatibleAdapter>,
    providers: Vec<ProviderInstanceDescriptor>,
}

impl OpenAiAdapterAsyncHandler {
    pub fn new(
        adapter: Arc<OpenAiCompatibleAdapter>,
        providers: Vec<ProviderInstanceDescriptor>,
    ) -> Result<Self, ProtocolError> {
        if providers.is_empty()
            || providers
                .iter()
                .any(|provider| provider.adapter_id != adapter.descriptor.adapter_id)
        {
            return Err(error(
                "agent.adapter.invalid_config",
                ProtocolErrorClass::NonRetryable,
                "runner providers must be non-empty and owned by this adapter",
            ));
        }
        Ok(Self {
            descriptor: orchestration_runner(RUNNER_ID, PLUGIN_ID)
                .accepts::<AgentModelGenerateProtocol>()
                .execution_class(ExecutionClass::Io)
                .invocation_mode(InvocationMode::AsyncReentrant)
                .concurrency(RunnerConcurrency::Reentrant {
                    max_inflight_batches: 32,
                    max_inflight_entries: 64,
                })
                .batch_capability(RunnerBatchCapability {
                    mode: RunnerMode::NativeBatch,
                    preferred_batch_size: 8,
                    max_batch_entries: 64,
                    max_inflight_batches: 32,
                    max_entry_concurrency: 64,
                    side_effect: RunnerSideEffect::External,
                    ..RunnerBatchCapability::default()
                })
                .build(),
            adapter,
            providers,
        })
    }
}

impl AsyncBatchHandler for OpenAiAdapterAsyncHandler {
    fn descriptor(&self) -> &mutsuki_runtime_sdk::contracts::RunnerDescriptor {
        &self.descriptor
    }

    fn run_batch(&self, _ctx: RunnerContext, batch: WorkBatch) -> AsyncCompletionFuture {
        let adapter = self.adapter.clone();
        let providers = self.providers.clone();
        Box::pin(async move {
            let tasks = match batch.row_payload_tasks() {
                Ok(tasks) => tasks,
                Err(err) => return Ok(CompletionBatch::from_error(&batch, err)),
            };
            let requests = batch.entries.iter().map(|entry| {
                let adapter = adapter.clone();
                let providers = providers.clone();
                let task = tasks
                    .iter()
                    .find(|task| task.task_id == entry.task_id)
                    .expect("validated row payload contains every entry")
                    .clone();
                let entry_id = entry.entry_id.clone();
                async move {
                    let decoded = serde_json::from_value::<
                        mutsuki_agent_contracts::AgentModelGenerateRequest,
                    >(task.payload.clone().into());
                    let completion = match decoded {
                        Ok(request) => {
                            let provider = request
                                .provider_hint
                                .as_ref()
                                .and_then(|hint| {
                                    providers
                                        .iter()
                                        .find(|provider| provider.provider_id == *hint)
                                })
                                .or_else(|| providers.first())
                                .cloned();
                            match provider {
                                Some(provider) => adapter
                                    .generate(
                                        provider,
                                        ModelGenerateRequest {
                                            request,
                                            tools: Vec::new(),
                                            structured_output: None,
                                            reasoning: None,
                                        },
                                    )
                                    .await
                                    .map(|output| {
                                        let mut result =
                                            RunnerResult::completed(task.task_id.clone());
                                        result.output = serde_json::to_value(output).ok();
                                        result
                                    })
                                    .map_err(|err| runtime_error(&task.task_id, err)),
                                None => Err(runtime_error(
                                    &task.task_id,
                                    error(
                                        "agent.adapter.provider_unavailable",
                                        ProtocolErrorClass::NonRetryable,
                                        "no provider is configured for the adapter runner",
                                    ),
                                )),
                            }
                        }
                        Err(_) => Err(runtime_error(
                            &task.task_id,
                            error(
                                "agent.adapter.invalid_request",
                                ProtocolErrorClass::NonRetryable,
                                "model request payload is invalid",
                            ),
                        )),
                    };
                    let (result, error) = match completion {
                        Ok(result) => (Some(result), None),
                        Err(error) => (None, Some(error)),
                    };
                    EntryCompletion {
                        entry_id,
                        task_id: task.task_id,
                        result,
                        error,
                    }
                }
            });
            let results = join_all(requests).await;
            Ok(CompletionBatch::from_results(&batch, results))
        })
    }
}

pub fn async_handler(
    adapter: Arc<OpenAiCompatibleAdapter>,
    providers: Vec<ProviderInstanceDescriptor>,
) -> Result<Arc<dyn AsyncBatchHandler>, ProtocolError> {
    Ok(Arc::new(OpenAiAdapterAsyncHandler::new(
        adapter, providers,
    )?))
}

fn runtime_error(
    task_id: impl AsRef<str>,
    value: ProtocolError,
) -> mutsuki_runtime_sdk::contracts::RuntimeError {
    let mut error =
        mutsuki_runtime_sdk::contracts::RuntimeError::new(value.code, PLUGIN_ID, task_id.as_ref());
    error.evidence.insert(
        "class".into(),
        mutsuki_runtime_sdk::contracts::ScalarValue::String(format!("{:?}", value.class)),
    );
    error.evidence.insert(
        "message".into(),
        mutsuki_runtime_sdk::contracts::ScalarValue::String(value.message),
    );
    error
}

fn endpoint(provider: &ProviderInstanceDescriptor) -> Result<Url, ProtocolError> {
    let mut endpoint = Url::parse(&provider.endpoint).map_err(|_| {
        error(
            "agent.adapter.invalid_endpoint",
            ProtocolErrorClass::NonRetryable,
            "provider endpoint is invalid",
        )
    })?;
    let loopback = matches!(endpoint.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
    if endpoint.scheme() != "https" && !loopback {
        return Err(error(
            "agent.adapter.invalid_endpoint",
            ProtocolErrorClass::NonRetryable,
            "provider endpoint must use https except for loopback conformance tests",
        ));
    }
    if endpoint.username() != "" || endpoint.password().is_some() {
        return Err(error(
            "agent.adapter.invalid_endpoint",
            ProtocolErrorClass::NonRetryable,
            "provider endpoint must not contain credentials",
        ));
    }
    if !endpoint.path().ends_with("/chat/completions") {
        let path = format!("{}/chat/completions", endpoint.path().trim_end_matches('/'));
        endpoint.set_path(&path);
    }
    Ok(endpoint)
}

#[cfg(test)]
fn payload(
    value: ModelGenerateRequest,
    stream: bool,
    compatibility: &BTreeMap<String, Value>,
) -> Result<Value, ProtocolError> {
    payload_for_endpoint(value, stream, compatibility, None)
}

fn supports_prompt_cache_key_for_endpoint(
    compatibility: &BTreeMap<String, Value>,
    endpoint_host: Option<&str>,
) -> bool {
    if let Some(explicit) = compatibility
        .get("supports_prompt_cache_key")
        .and_then(Value::as_bool)
    {
        return explicit;
    }
    match endpoint_host.map(str::to_ascii_lowercase) {
        None => true,
        Some(host) => host == "api.openai.com" || host.ends_with(".openai.azure.com"),
    }
}

fn payload_for_endpoint(
    value: ModelGenerateRequest,
    stream: bool,
    compatibility: &BTreeMap<String, Value>,
    endpoint_host: Option<&str>,
) -> Result<Value, ProtocolError> {
    let cache_policy = value.request.cache_policy.as_ref().filter(|p| p.enabled);
    let messages = value
        .request
        .messages
        .iter()
        .map(message_payload)
        .collect::<Result<Vec<_>, _>>()?;
    let mut payload = serde_json::Map::from_iter([
        ("model".into(), Value::String(value.request.model)),
        ("messages".into(), Value::Array(messages)),
        ("stream".into(), Value::Bool(stream)),
    ]);
    if stream
        && compatibility
            .get("stream_include_usage")
            .and_then(Value::as_bool)
            != Some(false)
    {
        payload.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(temperature) = value.request.temperature {
        payload.insert("temperature".into(), json!(temperature));
    }
    if let Some(max_tokens) = value.request.max_output_tokens {
        payload.insert("max_completion_tokens".into(), json!(max_tokens));
    }
    if supports_prompt_cache_key_for_endpoint(compatibility, endpoint_host)
        && let Some(prefix) = cache_policy
            .and_then(|p| p.cache_key_prefix.as_deref())
            .map(str::trim)
            .filter(|prefix| !prefix.is_empty())
    {
        let cache_key = match value
            .request
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(session_id) => format!("{prefix}:{session_id}"),
            None => prefix.to_owned(),
        };
        payload.insert("prompt_cache_key".into(), Value::String(cache_key));
    }
    if !value.tools.is_empty() {
        let mut tools = value.tools;
        if cache_policy.is_some_and(|p| p.deterministic_tool_order) {
            tools.sort_by(|a, b| a.name.cmp(&b.name));
        }
        payload.insert(
            "tools".into(),
            Value::Array(
                tools
                    .into_iter()
                    .map(|tool| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": tool.name,
                                "description": tool.description,
                                "parameters": tool.input_schema,
                            }
                        })
                    })
                    .collect(),
            ),
        );
    }
    if let Some(response_format) = value.structured_output {
        payload.insert("response_format".into(), response_format);
    }
    if compatibility
        .get("supports_reasoning_effort")
        .and_then(Value::as_bool)
        != Some(false)
        && let Some(reasoning) = value.reasoning
    {
        payload.insert("reasoning_effort".into(), reasoning);
    }
    Ok(Value::Object(payload))
}

pub(crate) fn format_document_text_block(filename: Option<&str>, text: &str) -> String {
    match filename.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("<document name=\"{name}\">\n{text}\n</document>"),
        None => format!("<document>\n{text}\n</document>"),
    }
}

fn message_payload(message: &AgentMessage) -> Result<Value, ProtocolError> {
    let role = match message.role {
        AgentRole::System => "system",
        AgentRole::User => "user",
        AgentRole::Assistant => "assistant",
        AgentRole::Tool => "tool",
    };
    let content = if message.parts.is_empty() {
        Value::String(message.content.clone())
    } else {
        let mut parts = Vec::new();
        if !message.content.is_empty() {
            parts.push(json!({"type": "text", "text": message.content}));
        }
        for part in &message.parts {
            match part {
                AgentContentPart::Text { text } => {
                    parts.push(json!({"type": "text", "text": text}));
                }
                AgentContentPart::Image {
                    resource,
                    mime_type,
                    ..
                } => {
                    if let Some(data_uri) =
                        image_data_uri(resource, mime_type, MAX_INLINE_MEDIA_BYTES)?
                    {
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": {
                                "url": data_uri,
                            }
                        }));
                    } else {
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": {
                                "url": format!("resource://{}", resource.ref_id.as_str()),
                                "mime_type": mime_type,
                            }
                        }));
                    }
                }
                AgentContentPart::Audio {
                    resource,
                    mime_type,
                    ..
                } => {
                    parts.push(json!({
                        "type": "input_audio",
                        "input_audio": {
                            "resource_ref": resource.ref_id,
                            "format": mime_type,
                        }
                    }));
                }
                AgentContentPart::Document {
                    resource,
                    mime_type,
                    filename,
                    ..
                } => {
                    if is_text_document_mime(mime_type)
                        && let Some(text) =
                            decode_utf8_document_text(resource, MAX_INLINE_TEXT_DOCUMENT_BYTES)?
                    {
                        parts.push(json!({
                            "type": "text",
                            "text": format_document_text_block(filename.as_deref(), &text),
                        }));
                    } else if !is_text_document_mime(mime_type)
                        && let Some(bytes) = read_resource_bytes(resource, MAX_INLINE_MEDIA_BYTES)?
                    {
                        let encoded = encode_base64(&bytes);
                        parts.push(json!({
                            "type": "file",
                            "file": {
                                "filename": filename
                                    .clone()
                                    .unwrap_or_else(|| resource.ref_id.as_str().to_owned()),
                                "file_data": format!("data:{mime_type};base64,{encoded}"),
                            }
                        }));
                    } else {
                        parts.push(json!({
                            "type": "file",
                            "file": {
                                "resource_ref": resource.ref_id,
                                "mime_type": mime_type,
                                "filename": filename,
                            }
                        }));
                    }
                }
                AgentContentPart::RemoteUrl { url, mime_type } => {
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": { "url": url, "mime_type": mime_type }
                    }));
                }
            }
        }
        Value::Array(parts)
    };
    let mut value = json!({"role": role, "content": content});
    if let Some(name) = &message.name {
        value["name"] = Value::String(name.clone());
    }
    if message.role == AgentRole::Assistant {
        if let Some(reasoning) = message
            .metadata
            .as_ref()
            .and_then(|metadata| {
                metadata
                    .get("reasoning_content")
                    .or_else(|| metadata.get("reasoning"))
            })
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            value["reasoning_content"] = Value::String(reasoning.to_owned());
        }
        if let Some(tool_calls) = message
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("tool_calls"))
            .and_then(|calls| serde_json::from_value::<Vec<AgentToolCall>>(calls.clone()).ok())
        {
            value["tool_calls"] = Value::Array(
                tool_calls
                    .into_iter()
                    .map(|call| {
                        json!({
                            "id": call.call_id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": call.input.to_string(),
                            }
                        })
                    })
                    .collect(),
            );
        }
    }
    if message.role == AgentRole::Tool
        && let Some(call_id) = message
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("call_id"))
            .and_then(Value::as_str)
    {
        value["tool_call_id"] = Value::String(call_id.into());
    }
    Ok(value)
}

fn parse_response(body: Value) -> Result<AgentModelGenerateResult, ProtocolError> {
    let message = body.pointer("/choices/0/message").ok_or_else(|| {
        error(
            "agent.adapter.invalid_response",
            ProtocolErrorClass::Protocol,
            "response is missing choices[0].message",
        )
    })?;
    let content = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let reasoning = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .or_else(|| message.get("reasoning_text"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let tool_calls = parse_tool_calls(message.get("tool_calls"))?;
    if content.is_empty() && tool_calls.is_empty() && reasoning.is_none() {
        return Err(error(
            "agent.adapter.invalid_response",
            ProtocolErrorClass::Protocol,
            "response contains neither content nor tool calls",
        ));
    }
    let stop_reason = map_stop_reason(
        body.pointer("/choices/0/finish_reason")
            .and_then(Value::as_str),
        !tool_calls.is_empty(),
    );
    let usage = body.get("usage").map(parse_usage_value).unwrap_or_default();
    Ok(AgentModelGenerateResult {
        message: AgentMessage::assistant(content),
        reasoning,
        stop_reason,
        tool_calls,
        usage,
        cost_microunits: 0,
        raw: Some(body),
        output_resource: None,
    })
}

fn map_stop_reason(reason: Option<&str>, has_tool_calls: bool) -> AgentModelStopReason {
    match reason {
        Some("tool_calls") => AgentModelStopReason::ToolCalls,
        Some("length") => AgentModelStopReason::Length,
        Some("content_filter") => AgentModelStopReason::ContentFilter,
        Some("stop") | None => {
            if has_tool_calls {
                AgentModelStopReason::ToolCalls
            } else {
                AgentModelStopReason::Stop
            }
        }
        Some(_) => AgentModelStopReason::Other,
    }
}

fn parse_usage_value(usage: &Value) -> AgentUsage {
    let input_tokens = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let output_tokens = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let total_tokens = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    let cache_read_tokens = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .unwrap_or_default();
    let cache_creation_tokens = usage
        .get("prompt_cache_miss_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
        })
        .unwrap_or_default();
    AgentUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_creation_tokens,
    }
}

fn parse_tool_calls(value: Option<&Value>) -> Result<Vec<AgentToolCall>, ProtocolError> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|call| {
            let call_id = call.get("id").and_then(Value::as_str).ok_or_else(|| {
                error(
                    "agent.adapter.invalid_response",
                    ProtocolErrorClass::Protocol,
                    "tool call is missing id",
                )
            })?;
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    error(
                        "agent.adapter.invalid_response",
                        ProtocolErrorClass::Protocol,
                        "tool call is missing function name",
                    )
                })?;
            let arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let input = serde_json::from_str(arguments).map_err(|_| {
                error(
                    "agent.adapter.invalid_response",
                    ProtocolErrorClass::Protocol,
                    "tool call arguments are invalid JSON",
                )
            })?;
            Ok(AgentToolCall {
                call_id: call_id.into(),
                name: name.into(),
                input,
            })
        })
        .collect()
}

#[derive(Default)]
struct PartialStreamToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct OpenAiSseAccumulator {
    sequence: u64,
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, PartialStreamToolCall>,
    finish_reason: Option<String>,
    usage: AgentUsage,
}

impl OpenAiSseAccumulator {
    fn next_seq(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    fn push_line(
        &mut self,
        line: &str,
        sink: &mut dyn FnMut(ModelStreamEvent),
    ) -> Result<bool, ProtocolError> {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            return Ok(false);
        };
        if data.is_empty() {
            return Ok(false);
        }
        if data == "[DONE]" {
            return Ok(true);
        }
        let value: Value = serde_json::from_str(data).map_err(|_| {
            error(
                "agent.adapter.invalid_stream",
                ProtocolErrorClass::Protocol,
                "stream event is not valid JSON",
            )
        })?;
        if let Some(choice) = value.pointer("/choices/0") {
            if let Some(delta) = choice.get("delta") {
                if let Some(reasoning) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .or_else(|| delta.get("reasoning_text"))
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    self.reasoning.push_str(reasoning);
                    let seq = self.next_seq();
                    sink(ModelStreamEvent::ReasoningDelta {
                        sequence: seq,
                        text: reasoning.to_owned(),
                    });
                }
                if let Some(text) = delta
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    self.content.push_str(text);
                    let seq = self.next_seq();
                    sink(ModelStreamEvent::MessageDelta {
                        sequence: seq,
                        text: text.to_owned(),
                    });
                }
                if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for (fallback_idx, item) in tool_calls.iter().enumerate() {
                        let idx = item
                            .get("index")
                            .and_then(Value::as_u64)
                            .and_then(|value| usize::try_from(value).ok())
                            .unwrap_or(fallback_idx);
                        let entry = self.tool_calls.entry(idx).or_default();
                        if let Some(id) = item.get("id").and_then(Value::as_str)
                            && !id.is_empty()
                        {
                            id.clone_into(&mut entry.id);
                        }
                        if let Some(name) = item.pointer("/function/name").and_then(Value::as_str)
                            && !name.is_empty()
                        {
                            entry.name.push_str(name);
                        }
                        if let Some(args) =
                            item.pointer("/function/arguments").and_then(Value::as_str)
                        {
                            entry.arguments.push_str(args);
                        }
                        let seq = self.next_seq();
                        sink(ModelStreamEvent::ToolCallDelta {
                            sequence: seq,
                            value: item.clone(),
                        });
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                self.finish_reason = Some(reason.to_owned());
            }
        }
        if let Some(usage) = value.get("usage").filter(|u| u.is_object()) {
            self.usage = parse_usage_value(usage);
            let seq = self.next_seq();
            sink(ModelStreamEvent::Usage {
                sequence: seq,
                value: self.usage.clone(),
            });
        }
        Ok(false)
    }

    fn finish(
        mut self,
        sink: Option<&dyn Fn(ModelStreamEvent)>,
    ) -> Result<AgentModelGenerateResult, ProtocolError> {
        let mut tool_calls = Vec::with_capacity(self.tool_calls.len());
        for (idx, partial) in std::mem::take(&mut self.tool_calls) {
            let call_id = if partial.id.trim().is_empty() {
                format!("call_{idx}")
            } else {
                partial.id
            };
            if partial.name.trim().is_empty() {
                return Err(error(
                    "agent.adapter.invalid_stream",
                    ProtocolErrorClass::Protocol,
                    "streamed tool call is missing function name",
                ));
            }
            let args_raw = partial.arguments.trim();
            let input = if args_raw.is_empty() {
                json!({})
            } else {
                serde_json::from_str(args_raw).map_err(|_| {
                    error(
                        "agent.adapter.invalid_stream",
                        ProtocolErrorClass::Protocol,
                        "streamed tool call arguments are invalid JSON",
                    )
                })?
            };
            tool_calls.push(AgentToolCall {
                call_id,
                name: partial.name,
                input,
            });
        }
        let reasoning_text = std::mem::take(&mut self.reasoning);
        let reasoning = (!reasoning_text.is_empty()).then_some(reasoning_text);
        let content = std::mem::take(&mut self.content);
        if content.is_empty() && tool_calls.is_empty() && reasoning.is_none() {
            return Err(error(
                "agent.adapter.invalid_stream",
                ProtocolErrorClass::Protocol,
                "stream ended without content or tool calls",
            ));
        }
        let stop_reason = map_stop_reason(self.finish_reason.as_deref(), !tool_calls.is_empty());
        let result = AgentModelGenerateResult {
            message: AgentMessage::assistant(content),
            reasoning: reasoning.clone(),
            stop_reason: stop_reason.clone(),
            tool_calls: tool_calls.clone(),
            usage: self.usage.clone(),
            cost_microunits: 0,
            raw: None,
            output_resource: None,
        };
        if let Some(sink) = sink {
            let seq = self.next_seq();
            sink(ModelStreamEvent::Completed {
                sequence: seq,
                result: Box::new(AgentModelStreamResult {
                    stream: mutsuki_agent_sdk::stream_resource_ref(
                        PLUGIN_ID,
                        format!("stream-{seq}"),
                    ),
                    message: result.message.clone(),
                    reasoning,
                    stop_reason,
                    tool_calls,
                    usage: result.usage.clone(),
                    cost_microunits: 0,
                }),
            });
        }
        Ok(result)
    }
}

#[cfg(test)]
fn parse_sse(body: &str) -> Result<Vec<ModelStreamEvent>, ProtocolError> {
    let mut events = Vec::new();
    let mut accumulator = OpenAiSseAccumulator::default();
    for line in body.lines() {
        let done = accumulator.push_line(line, &mut |event| events.push(event))?;
        if done {
            break;
        }
    }
    Ok(events)
}

pub(crate) fn retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

pub(crate) fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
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
    let target_unix_secs = parse_imf_fixdate_unix_secs(raw)?;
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

fn parse_imf_fixdate_unix_secs(raw: &str) -> Option<u64> {
    // Format: "Wed, 21 Oct 2015 07:28:00 GMT"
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
    // Howard Hinnant's civil-from-days inverse (UTC)
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second;
    u64::try_from(secs).ok()
}

pub(crate) fn compute_retry_delay(
    attempt: u64,
    base_delay_ms: u64,
    retry_after_ms: Option<u64>,
) -> Duration {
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

pub(crate) fn compute_retry_delay_with_jitter(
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

pub(crate) async fn http_error_from_response(response: reqwest::Response) -> ProtocolError {
    let status = response.status();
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
            .pointer("/error/code")
            .or_else(|| json.get("code"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let msg = json
            .pointer("/error/message")
            .or_else(|| json.get("message"))
            .or_else(|| json.get("detail"))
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

pub(crate) fn status_error_with_body(status: StatusCode, body: &str) -> ProtocolError {
    let mut err = status_error(status);
    if let Some(detail) = summarize_error_body(body) {
        err.message = format!("{}: {detail}", err.message);
    }
    err
}

pub(crate) fn status_error(status: StatusCode) -> ProtocolError {
    let class = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ProtocolErrorClass::Authentication,
        StatusCode::TOO_MANY_REQUESTS => ProtocolErrorClass::RateLimited,
        status if status.is_server_error() => ProtocolErrorClass::Retryable,
        _ => ProtocolErrorClass::NonRetryable,
    };
    error(
        "agent.adapter.http_status",
        class,
        format!("model endpoint returned HTTP {}", status.as_u16()),
    )
}

pub(crate) fn transport_error(value: &reqwest::Error) -> ProtocolError {
    let class = if value.is_timeout() {
        ProtocolErrorClass::Timeout
    } else {
        ProtocolErrorClass::Retryable
    };
    error(
        "agent.adapter.transport",
        class,
        if value.is_timeout() {
            "model request timed out"
        } else {
            "model transport failed"
        },
    )
}

pub(crate) fn error(
    code: impl Into<String>,
    class: ProtocolErrorClass,
    message: impl Into<String>,
) -> ProtocolError {
    ProtocolError {
        code: code.into(),
        class,
        message: message.into(),
        retry_after_ms: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Instant;

    use mutsuki_agent_adapter_api::{CredentialFuture, CredentialValue};
    use mutsuki_agent_contracts::{
        AGENT_MODEL_GENERATE_PROTOCOL, AgentContentPart, AgentToolDescriptor, CredentialRef,
        ModelCapability, ToolSideEffect,
    };
    use mutsuki_runtime_sdk::contracts::{
        BatchEntry, BatchPayload, DispatchLane, OrderingRequirement, Task, TaskLeaseId,
        WorkResourcePlan,
    };

    use super::*;

    struct TestCredentials;

    impl CredentialBroker for TestCredentials {
        fn resolve(&self, _credential: CredentialRef) -> CredentialFuture {
            Box::pin(async { CredentialValue::new("TEST_SECRET") })
        }
    }

    struct SelectiveCredentials;

    impl CredentialBroker for SelectiveCredentials {
        fn resolve(&self, credential: CredentialRef) -> CredentialFuture {
            Box::pin(async move {
                if credential.credential_id == "unavailable" {
                    Err(error(
                        "agent.credential.unavailable",
                        ProtocolErrorClass::NonRetryable,
                        "provider credential is unavailable",
                    ))
                } else {
                    CredentialValue::new("TEST_SECRET")
                }
            })
        }
    }

    fn descriptor() -> ModelProtocolAdapterDescriptor {
        ModelProtocolAdapterDescriptor {
            adapter_id: "openai-compatible".into(),
            protocol: "openai.chat-completions".into(),
            version: "1".into(),
            runner_id: "agent.adapter.openai-compatible".into(),
            capability: ModelCapability {
                context_window: 128_000,
                streaming: true,
                tools: true,
                structured_output: true,
                ..ModelCapability::default()
            },
        }
    }

    fn provider(endpoint: String) -> ProviderInstanceDescriptor {
        ProviderInstanceDescriptor {
            provider_id: "provider-a".into(),
            adapter_id: "openai-compatible".into(),
            endpoint,
            credential: CredentialRef {
                credential_id: "test".into(),
                revision: 1,
            },
            models: BTreeMap::from([("model".into(), descriptor().capability)]),
            headers: BTreeMap::new(),
            compatibility: BTreeMap::from([
                ("timeout_ms".into(), json!(1_000)),
                ("max_retries".into(), json!(0)),
            ]),
            remote_execution_allowed: true,
        }
    }

    #[test]
    fn tool_loop_messages_preserve_assistant_calls_and_tool_results() {
        let call = AgentToolCall {
            call_id: "call-1".into(),
            name: "computer.fs.read".into(),
            input: json!({"path": "README.md"}),
        };
        let mut assistant = AgentMessage::assistant("");
        assistant.metadata = Some(json!({"tool_calls": [call]}));
        let assistant_payload = message_payload(&assistant).unwrap();
        assert_eq!(assistant_payload["tool_calls"][0]["id"], "call-1");
        assert_eq!(
            assistant_payload["tool_calls"][0]["function"]["name"],
            "computer.fs.read"
        );

        let tool = AgentMessage {
            role: AgentRole::Tool,
            content: json!({"kind": "read", "content": "hello"}).to_string(),
            name: Some("computer.fs.read".into()),
            metadata: Some(json!({"call_id": "call-1"})),
            parts: Vec::new(),
        };
        let tool_payload = message_payload(&tool).unwrap();
        assert_eq!(tool_payload["role"], "tool");
        assert_eq!(tool_payload["tool_call_id"], "call-1");
    }

    fn request() -> ModelGenerateRequest {
        let mut tool = AgentToolDescriptor::new("echo", "test.echo@1", "echo value");
        tool.side_effect = ToolSideEffect::None;
        tool.input_schema = json!({"type": "object"});
        ModelGenerateRequest {
            request: mutsuki_agent_contracts::AgentModelGenerateRequest {
                model: "model".into(),
                messages: vec![AgentMessage::user("hello")],
                temperature: None,
                max_output_tokens: Some(128),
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
            structured_output: Some(json!({
                "type": "json_schema",
                "json_schema": {"name": "answer", "schema": {"type": "object"}}
            })),
            reasoning: None,
        }
    }

    #[tokio::test]
    async fn image_resource_part_is_encoded_for_protocol_generate() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 16_384];
            let read = stream.read(&mut bytes).unwrap();
            let request = String::from_utf8_lossy(&bytes[..read]);
            assert!(request.contains("img-1"));
            assert!(request.contains("image_url"));
            assert!(request.contains("resource://"));
            let payload = r#"{"choices":[{"message":{"role":"assistant","content":"saw image"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
            let body = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            stream.write_all(body.as_bytes()).unwrap();
        });
        let adapter =
            OpenAiCompatibleAdapter::new(descriptor(), Arc::new(TestCredentials)).unwrap();
        let image = AgentMessage::user("describe").with_parts(vec![AgentContentPart::Image {
            resource: mutsuki_agent_sdk::stream_resource_ref("test", "img-1"),
            mime_type: "image/png".into(),
            width: Some(32),
            height: Some(32),
            size_bytes: Some(128),
            provenance: None,
        }]);
        let mut generate = request();
        generate.request.messages = vec![image];
        let result = adapter
            .generate(
                provider(format!("http://{address}/v1/chat/completions")),
                generate,
            )
            .await
            .unwrap();
        assert_eq!(result.message.content, "saw image");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn protocol_adapter_sends_tools_and_structured_output_and_parses_tool_call() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 16_384];
            let read = stream.read(&mut bytes).unwrap();
            let request = String::from_utf8_lossy(&bytes[..read]);
            assert!(request.contains("authorization: Bearer TEST_SECRET"));
            assert!(request.contains("\"tools\""));
            assert!(request.contains("\"response_format\""));
            let body = json!({
                "choices": [{
                    "finish_reason": "tool_calls",
                    "message": {
                        "content": null,
                        "tool_calls": [{
                            "id": "call-1",
                            "type": "function",
                            "function": {"name": "echo", "arguments": "{\"value\":\"ping\"}"}
                        }]
                    }
                }],
                "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let adapter =
            OpenAiCompatibleAdapter::new(descriptor(), Arc::new(TestCredentials)).unwrap();
        let result = adapter
            .generate(provider(format!("http://{address}/v1")), request())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, AgentModelStopReason::ToolCalls);
        assert_eq!(result.tool_calls[0].name, "echo");
        assert_eq!(result.usage.total_tokens, 5);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn retryable_status_retries_but_non_retryable_status_does_not() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = [0_u8; 16_384];
                let _bytes_read = stream.read(&mut bytes).unwrap();
                if attempt == 0 {
                    write!(
                        stream,
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                } else {
                    let body = json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {"content": "retried"}
                        }],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                    })
                    .to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            }
        });
        let adapter =
            OpenAiCompatibleAdapter::new(descriptor(), Arc::new(TestCredentials)).unwrap();
        let mut retrying_provider = provider(format!("http://{address}/v1"));
        retrying_provider
            .compatibility
            .insert("max_retries".into(), json!(1));
        let result = adapter
            .generate(retrying_provider, request())
            .await
            .unwrap();
        assert_eq!(result.message.content, "retried");
        server.join().unwrap();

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
        let error = adapter
            .generate(provider(format!("http://{address}/v1")), request())
            .await
            .unwrap_err();
        assert_eq!(error.class, ProtocolErrorClass::NonRetryable);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn timeout_is_classified_and_respects_provider_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 16_384];
            let _bytes_read = stream.read(&mut bytes).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });
        let adapter =
            OpenAiCompatibleAdapter::new(descriptor(), Arc::new(TestCredentials)).unwrap();
        let mut timeout_provider = provider(format!("http://{address}/v1"));
        timeout_provider
            .compatibility
            .insert("timeout_ms".into(), json!(20));
        let started = Instant::now();
        let error = adapter
            .generate(timeout_provider, request())
            .await
            .unwrap_err();
        assert_eq!(error.class, ProtocolErrorClass::Timeout);
        assert!(started.elapsed() < Duration::from_millis(90));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn unavailable_provider_credential_does_not_break_another_session() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 16_384];
            let _bytes_read = stream.read(&mut bytes).unwrap();
            let body = json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"content": "healthy session completed"}
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });

        let adapter = Arc::new(
            OpenAiCompatibleAdapter::new(descriptor(), Arc::new(SelectiveCredentials)).unwrap(),
        );
        let mut unavailable_provider = provider(format!("http://{address}/v1"));
        unavailable_provider.provider_id = "provider-unavailable".into();
        unavailable_provider.credential.credential_id = "unavailable".into();
        let mut healthy_provider = provider(format!("http://{address}/v1"));
        healthy_provider.provider_id = "provider-healthy".into();
        healthy_provider.credential.credential_id = "healthy".into();
        let handler =
            OpenAiAdapterAsyncHandler::new(adapter, vec![unavailable_provider, healthy_provider])
                .unwrap();

        let mut unavailable_request = request().request;
        unavailable_request.provider_hint = Some("provider-unavailable".into());
        unavailable_request.session_id = Some("session-unavailable".into());
        let mut healthy_request = request().request;
        healthy_request.provider_hint = Some("provider-healthy".into());
        healthy_request.session_id = Some("session-healthy".into());
        let tasks = vec![
            Task::new(
                "task-unavailable",
                AGENT_MODEL_GENERATE_PROTOCOL,
                serde_json::to_value(unavailable_request).unwrap(),
            ),
            Task::new(
                "task-healthy",
                AGENT_MODEL_GENERATE_PROTOCOL,
                serde_json::to_value(healthy_request).unwrap(),
            ),
        ];
        let batch = WorkBatch {
            batch_id: "batch:credential-isolation".into(),
            tick_id: "tick:credential-isolation".into(),
            batch_key: RUNNER_ID.into(),
            entries: tasks
                .iter()
                .enumerate()
                .map(|(index, task)| BatchEntry {
                    entry_id: format!("entry-{index}").into(),
                    task_id: task.task_id.clone(),
                    trace_id: None,
                    parent_id: None,
                    payload_index: index,
                    resource_requirement_indices: Vec::new(),
                    cancel_index: None,
                    deadline_tick: None,
                    priority: 0,
                    lane: DispatchLane::Normal,
                    ordering: OrderingRequirement::PreserveSubmitOrder,
                })
                .collect(),
            payload: BatchPayload::from_tasks(&tasks),
            resource_plan: WorkResourcePlan::empty(),
            task_leases: Vec::new(),
        };
        let completion = handler
            .run_batch(
                RunnerContext::new(
                    1,
                    1,
                    "executor:credential-isolation",
                    Vec::<TaskLeaseId>::new(),
                    "batch:credential-isolation",
                )
                .with_batch("batch:credential-isolation", 2),
                batch,
            )
            .await
            .unwrap();

        assert_eq!(
            completion.results[0].error.as_ref().unwrap().code,
            "agent.credential.unavailable"
        );
        assert!(completion.results[0].result.is_none());
        assert!(completion.results[1].error.is_none());
        assert!(completion.results[1].result.is_some());
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_model_future_cancels_the_inflight_transport() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let (closed_tx, closed_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 16_384];
            let _bytes_read = stream.read(&mut bytes).unwrap();
            accepted_tx.send(()).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let closed = matches!(stream.read(&mut bytes), Ok(0) | Err(_));
            closed_tx.send(closed).unwrap();
        });
        let adapter = Arc::new(
            OpenAiCompatibleAdapter::new(descriptor(), Arc::new(TestCredentials)).unwrap(),
        );
        let provider = provider(format!("http://{address}/v1"));
        let request = request();
        let handle = tokio::spawn(async move { adapter.generate(provider, request).await });
        accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        handle.abort();
        let _ = handle.await;
        assert!(
            closed_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "aborting the Host-driven adapter future must release its HTTP request"
        );
        server.join().unwrap();
    }

    #[test]
    fn streaming_events_are_normalized_with_monotonic_sequence() {
        let events = parse_sse(
            "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"reasoning\":\"b\"}}]}\n\n\
             data: [DONE]\n\n",
        )
        .unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            ModelStreamEvent::MessageDelta { sequence: 1, text } if text == "a"
        ));
        assert!(matches!(
            &events[1],
            ModelStreamEvent::ReasoningDelta { sequence: 2, text } if text == "b"
        ));
    }

    #[test]
    fn chat_completions_applies_cache_policy_and_parses_deepseek_and_openai_cache_usage() {
        let mut req = request();
        req.request.session_id = Some("sess-42".into());
        req.request.cache_policy = Some(mutsuki_agent_contracts::ContextCachePolicy {
            enabled: true,
            deterministic_tool_order: true,
            anthropic_ephemeral_breakpoints: false,
            cache_key_prefix: Some("lilia".into()),
        });
        req.tools = vec![
            AgentToolDescriptor::new("z_tool", "test.z@1", "z"),
            AgentToolDescriptor::new("a_tool", "test.a@1", "a"),
        ];
        let body = payload(req, false, &BTreeMap::new()).unwrap();
        assert_eq!(body["prompt_cache_key"], "lilia:sess-42");
        assert_eq!(body["tools"][0]["function"]["name"], "a_tool");
        assert_eq!(body["tools"][1]["function"]["name"], "z_tool");

        let deepseek = parse_response(json!({
            "choices": [{"finish_reason": "stop", "message": {"content": "ok"}}],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "total_tokens": 120,
                "prompt_cache_hit_tokens": 90,
                "prompt_cache_miss_tokens": 10
            }
        }))
        .unwrap();
        assert_eq!(deepseek.usage.cache_read_tokens, 90);
        assert_eq!(deepseek.usage.cache_creation_tokens, 10);
        assert_eq!(deepseek.usage.cache_hit_ratio(), Some(0.9));

        let openai = parse_response(json!({
            "choices": [{"finish_reason": "stop", "message": {"content": "ok"}}],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "total_tokens": 120,
                "prompt_tokens_details": {"cached_tokens": 75}
            }
        }))
        .unwrap();
        assert_eq!(openai.usage.cache_read_tokens, 75);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_with_sink_delivers_incremental_chunks_reasoning_tool_calls_and_usage() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (first_received_tx, first_received_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 16_384];
            let read = stream.read(&mut bytes).unwrap();
            let req_text = String::from_utf8_lossy(&bytes[..read]);
            assert!(!req_text.to_ascii_lowercase().contains("authorization:"));
            assert!(req_text.contains("\"stream\":true"));
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let write_chunk = |stream: &mut std::net::TcpStream, body: &str| {
                write!(stream, "{:X}\r\n{body}\r\n", body.len()).unwrap();
                stream.flush().unwrap();
            };
            // Send reasoning + first UTF-8 split text chunk before pausing
            write_chunk(
                &mut stream,
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n",
            );
            write_chunk(
                &mut stream,
                "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
            );
            first_received_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("client must receive incremental chunk before stream closes");
            write_chunk(
                &mut stream,
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"text\\\":\"}}]}}]}\n\n",
            );
            write_chunk(
                &mut stream,
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"ok\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            );
            write_chunk(
                &mut stream,
                "data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"prompt_cache_hit_tokens\":8,\"prompt_cache_miss_tokens\":2}}\n\n",
            );
            write_chunk(&mut stream, "data: [DONE]\n\n");
            stream.write_all(b"0\r\n\r\n").unwrap();
            stream.flush().unwrap();
        });

        let adapter =
            OpenAiCompatibleAdapter::new(descriptor(), Arc::new(TestCredentials)).unwrap();
        let mut keyless_provider = provider(format!("http://{address}/v1"));
        keyless_provider.credential.credential_id = String::new();

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_for_sink = Arc::clone(&events);
        let signaled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signaled_for_sink = Arc::clone(&signaled);
        let sink: ModelStreamSink = Arc::new(move |event| {
            if matches!(&event, ModelStreamEvent::MessageDelta { text, .. } if text == "你好")
                && !signaled_for_sink.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = first_received_tx.send(());
            }
            events_for_sink.lock().unwrap().push(event);
        });

        let result = adapter
            .stream_with_sink(keyless_provider, request(), sink)
            .await
            .unwrap();
        assert_eq!(result.message.content, "你好");
        assert_eq!(result.reasoning.as_deref(), Some("think "));
        assert_eq!(result.stop_reason, AgentModelStopReason::ToolCalls);
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].call_id, "call_1");
        assert_eq!(result.tool_calls[0].name, "echo");
        assert_eq!(result.tool_calls[0].input, json!({"text": "ok"}));
        assert_eq!(result.usage.cache_read_tokens, 8);
        assert_eq!(result.usage.cache_creation_tokens, 2);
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
                .any(|e| matches!(e, ModelStreamEvent::ToolCallDelta { .. }))
        );
        assert!(
            collected
                .iter()
                .any(|e| matches!(e, ModelStreamEvent::Completed { .. }))
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn chat_completions_encodes_mmap_image_and_document_parts_over_http() {
        let dir =
            std::env::temp_dir().join(format!("mutsuki-openai-multimodal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png_path = dir.join("sample.png");
        let note_path = dir.join("note.txt");
        let pdf_path = dir.join("doc.pdf");
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(&note_path, b"hello attachment").unwrap();
        std::fs::write(&pdf_path, b"%PDF-1.4").unwrap();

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

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0_u8; 4096];
            let body: Value = loop {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&chunk[..n]);
                if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
                    let len = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .map(str::trim)
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap();
                    let body_start = header_end + 4;
                    if buf.len() >= body_start + len {
                        break serde_json::from_slice(&buf[body_start..body_start + len]).unwrap();
                    }
                }
            };
            tx.send(body).unwrap();
            let resp = json!({
                "choices": [{"finish_reason": "stop", "message": {"content": "ok"}}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6}
            })
            .to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.len(),
                resp
            );
            stream.write_all(http.as_bytes()).unwrap();
        });

        let adapter =
            OpenAiCompatibleAdapter::new(descriptor(), Arc::new(TestCredentials)).unwrap();
        let mut req = request();
        let mut msg = AgentMessage::user("inspect attachments");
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
                resource: mmap_ref("doc-txt", &note_path),
                mime_type: "text/plain".into(),
                filename: Some("note.txt".into()),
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
        ];
        req.request.messages = vec![msg];

        let result = adapter
            .generate(provider(format!("http://{address}/v1")), req)
            .await
            .unwrap();
        assert_eq!(result.message.content, "ok");

        let sent = rx.recv().unwrap();
        let parts = sent["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(
            parts[1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert_eq!(parts[2]["type"], "text");
        assert!(
            parts[2]["text"]
                .as_str()
                .unwrap()
                .contains("<document name=\"note.txt\">\nhello attachment\n</document>")
        );
        assert_eq!(parts[3]["type"], "file");
        assert_eq!(parts[3]["file"]["filename"], "doc.pdf");
        assert_eq!(
            parts[3]["file"]["file_data"],
            "data:application/pdf;base64,JVBERi0xLjQ="
        );

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trailing_context_stays_after_transcript_in_chat_completions_payload() {
        let transcript = vec![
            AgentMessage::user("turn 1"),
            AgentMessage::assistant("answer 1"),
            AgentMessage::user("turn 2"),
        ];
        let injections = vec![
            mutsuki_agent_contracts::ContextInjection::new(
                "stable prefix instructions",
                mutsuki_agent_contracts::ContextProvenance::new("prompt", "prompt", "sys", "1"),
            ),
            mutsuki_agent_contracts::ContextInjection::trailing(
                "volatile trailing context",
                mutsuki_agent_contracts::ContextProvenance::new(
                    "provider",
                    "context_provider",
                    "status",
                    "2",
                ),
            ),
        ];
        let mut req = request();
        req.request.messages =
            mutsuki_agent_contracts::apply_injections_to_messages(&injections, &transcript);
        let built = payload(req, false, &BTreeMap::new()).unwrap();
        let msgs = built["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "stable prefix instructions");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "turn 1");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "answer 1");
        assert_eq!(msgs[3]["role"], "system");
        assert_eq!(msgs[3]["content"], "volatile trailing context");
        assert_eq!(msgs[4]["role"], "user");
        assert_eq!(msgs[4]["content"], "turn 2");
    }

    #[test]
    fn retry_after_parsing_and_backoff_calculation_are_bounded() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(parse_retry_after_ms(&headers), None);

        headers.insert(reqwest::header::RETRY_AFTER, "2".parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), Some(2_000));

        headers.insert(reqwest::header::RETRY_AFTER, "99".parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), Some(MAX_RETRY_DELAY_MS));

        headers.insert(reqwest::header::RETRY_AFTER, "invalid".parse().unwrap());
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
            compute_retry_delay(12, 250, None),
            Duration::from_millis(MAX_RETRY_DELAY_MS)
        );
        assert_eq!(compute_retry_delay(0, 0, None), Duration::ZERO);
        assert_eq!(
            compute_retry_delay(0, 250, Some(1_500)),
            Duration::from_millis(1_500)
        );
    }

    #[tokio::test]
    async fn retry_429_respects_retry_after_and_propagates_retry_after_on_exhaustion() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for idx in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = [0_u8; 8192];
                let _ = stream.read(&mut bytes).unwrap();
                let response = match idx {
                    0 => "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    1 => {
                        let body = json!({
                            "choices": [{"finish_reason": "stop", "message": {"content": "retried-ok"}}],
                            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    _ => "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 5\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let adapter =
            OpenAiCompatibleAdapter::new(descriptor(), Arc::new(TestCredentials)).unwrap();
        let mut p = provider(format!("http://{address}/v1"));
        p.compatibility.insert("max_retries".into(), json!(1));
        p.compatibility
            .insert("retry_base_delay_ms".into(), json!(0));
        let ok = adapter.generate(p.clone(), request()).await.unwrap();
        assert_eq!(ok.message.content, "retried-ok");

        p.compatibility.insert("max_retries".into(), json!(0));
        let err = adapter.generate(p, request()).await.unwrap_err();
        assert_eq!(err.class, ProtocolErrorClass::RateLimited);
        assert_eq!(err.retry_after_ms, Some(5_000));
        server.join().unwrap();
    }

    #[test]
    fn http_error_body_and_deepseek_reasoning_and_cache_key_gating_work() {
        let err = status_error_with_body(
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}"#,
        );
        assert!(err.message.contains("context_length_exceeded"));
        assert!(err.message.contains("maximum context length exceeded"));

        let mut assistant = AgentMessage::assistant("");
        assistant.metadata = Some(json!({
            "reasoning_content": "step by step",
            "tool_calls": [AgentToolCall {
                call_id: "c1".into(),
                name: "read".into(),
                input: json!({}),
            }]
        }));
        let msg_json = message_payload(&assistant).unwrap();
        assert_eq!(msg_json["reasoning_content"], "step by step");
        assert_eq!(msg_json["tool_calls"][0]["id"], "c1");

        let mut req = request();
        req.request.session_id = Some("sess-1".into());
        req.request.cache_policy = Some(mutsuki_agent_contracts::ContextCachePolicy {
            enabled: true,
            deterministic_tool_order: true,
            anthropic_ephemeral_breakpoints: false,
            cache_key_prefix: Some("lilia".into()),
        });
        let deepseek_body = payload_for_endpoint(
            req.clone(),
            false,
            &BTreeMap::new(),
            Some("api.deepseek.com"),
        )
        .unwrap();
        assert!(deepseek_body.get("prompt_cache_key").is_none());

        let openai_body =
            payload_for_endpoint(req, false, &BTreeMap::new(), Some("api.openai.com")).unwrap();
        assert_eq!(openai_body["prompt_cache_key"], "lilia:sess-1");

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after-ms", "1250".parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), Some(1_250));
    }
}
