use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mutsuki_agent_adapter_api::{ModelProtocolAdapter, ModelStreamSink};
use mutsuki_agent_contracts::{
    AgentError, AgentMessage, AgentModelGenerateRequest, AgentModelGenerateResult,
    AgentModelStopReason, AgentModelStreamRequest, AgentModelStreamResult, AgentResult, AgentRole,
    AgentToolCall, AgentToolDescriptor, AgentUsage, ModelGenerateRequest, ModelStreamEvent,
    ProtocolError, ProviderInstanceDescriptor,
};
use mutsuki_agent_sdk::stream_resource_ref;

use crate::PLUGIN_ID;

pub trait ModelProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn generate(&self, request: AgentModelGenerateRequest)
    -> AgentResult<AgentModelGenerateResult>;

    fn generate_async(&self, request: AgentModelGenerateRequest) -> ModelProviderFuture {
        let result = self.generate(request);
        Box::pin(async move { result })
    }

    fn stream_async(
        &self,
        request: AgentModelGenerateRequest,
        sink: ModelStreamSink,
    ) -> ModelProviderFuture {
        let future = self.generate_async(request);
        Box::pin(async move {
            let result = future.await?;
            let mut seq = 0_u64;
            if let Some(reasoning) = result.reasoning.as_deref()
                && !reasoning.is_empty()
            {
                seq += 1;
                sink(ModelStreamEvent::ReasoningDelta {
                    sequence: seq,
                    text: reasoning.to_owned(),
                });
            }
            if !result.message.content.is_empty() {
                seq += 1;
                sink(ModelStreamEvent::MessageDelta {
                    sequence: seq,
                    text: result.message.content.clone(),
                });
            }
            seq += 1;
            sink(ModelStreamEvent::Usage {
                sequence: seq,
                value: result.usage.clone(),
            });
            Ok(result)
        })
    }
}

pub type ModelProviderFuture =
    Pin<Box<dyn Future<Output = AgentResult<AgentModelGenerateResult>> + Send + 'static>>;

/// Bridges a protocol-level Model Adapter into the ModelGateway effect Runner.
///
/// Products inject the concrete Provider instance and credential-backed Adapter;
/// AgentLoop still reaches it only through the declared model Runner/TaskPool.
#[derive(Clone)]
pub struct AdapterBackedModelProvider {
    provider: ProviderInstanceDescriptor,
    adapter: Arc<dyn ModelProtocolAdapter>,
    tools: Arc<Vec<AgentToolDescriptor>>,
}

impl AdapterBackedModelProvider {
    pub fn new(
        provider: ProviderInstanceDescriptor,
        adapter: Arc<dyn ModelProtocolAdapter>,
        tools: Vec<AgentToolDescriptor>,
    ) -> AgentResult<Self> {
        if provider.provider_id.trim().is_empty() {
            return Err(AgentError::invalid_input("provider_id is required"));
        }
        if provider.adapter_id != adapter.descriptor().adapter_id {
            return Err(AgentError::invalid_input(format!(
                "provider `{}` selects adapter `{}` but received `{}`",
                provider.provider_id,
                provider.adapter_id,
                adapter.descriptor().adapter_id
            )));
        }
        Ok(Self {
            provider,
            adapter,
            tools: Arc::new(tools),
        })
    }

    fn adapter_request(&self, mut request: AgentModelGenerateRequest) -> ModelGenerateRequest {
        let reasoning = request
            .metadata
            .as_ref()
            .and_then(|metadata| {
                metadata
                    .get("reasoning")
                    .or_else(|| metadata.get("reasoningEffort"))
            })
            .cloned();
        let tools = if request.tools_explicit || !request.tools.is_empty() {
            std::mem::take(&mut request.tools)
        } else {
            self.tools.as_ref().clone()
        };
        ModelGenerateRequest {
            request,
            tools,
            structured_output: None,
            reasoning,
        }
    }
}

impl ModelProvider for AdapterBackedModelProvider {
    fn provider_id(&self) -> &str {
        &self.provider.provider_id
    }

    fn generate(
        &self,
        _request: AgentModelGenerateRequest,
    ) -> AgentResult<AgentModelGenerateResult> {
        Err(AgentError::new(
            "agent.model.effect_runner_required",
            "protocol Model Adapters may only execute in the ModelGateway effect Runner",
        ))
    }

    fn generate_async(&self, request: AgentModelGenerateRequest) -> ModelProviderFuture {
        let provider = self.provider.clone();
        let adapter = self.adapter.clone();
        let request = self.adapter_request(request);
        Box::pin(async move {
            adapter
                .generate(provider, request)
                .await
                .map_err(protocol_agent_error)
        })
    }

    fn stream_async(
        &self,
        request: AgentModelGenerateRequest,
        sink: ModelStreamSink,
    ) -> ModelProviderFuture {
        let provider = self.provider.clone();
        let adapter = self.adapter.clone();
        let request = self.adapter_request(request);
        Box::pin(async move {
            adapter
                .stream_with_sink(provider, request, sink)
                .await
                .map_err(protocol_agent_error)
        })
    }
}

fn protocol_agent_error(error: ProtocolError) -> AgentError {
    let message = match error.retry_after_ms {
        Some(ms) if !error.message.to_ascii_lowercase().contains("retry_after") => {
            format!("{} (retry_after={ms}ms)", error.message)
        }
        _ => error.message,
    };
    AgentError::new(error.code, message)
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveModelStreamEvent {
    pub session_id: String,
    pub turn_id: Option<String>,
    pub event: ModelStreamEvent,
}

type SubscriberList = Vec<(u64, mpsc::Sender<LiveModelStreamEvent>)>;
type SubscriberMap = Arc<Mutex<BTreeMap<String, SubscriberList>>>;

pub struct ModelStreamSubscription {
    session_id: String,
    subscriber_id: u64,
    receiver: mpsc::Receiver<LiveModelStreamEvent>,
    subscribers: SubscriberMap,
}

impl ModelStreamSubscription {
    pub fn recv_timeout(&self, timeout: Duration) -> Option<LiveModelStreamEvent> {
        self.receiver.recv_timeout(timeout).ok()
    }

    pub fn try_recv(&self) -> Option<LiveModelStreamEvent> {
        self.receiver.try_recv().ok()
    }
}

impl Drop for ModelStreamSubscription {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.subscribers.lock()
            && let Some(entries) = guard.get_mut(&self.session_id)
        {
            entries.retain(|(id, _)| *id != self.subscriber_id);
            if entries.is_empty() {
                guard.remove(&self.session_id);
            }
        }
    }
}

#[derive(Clone)]
pub struct ModelGateway {
    default_provider: Arc<Mutex<String>>,
    providers: Arc<Mutex<BTreeMap<String, Arc<dyn ModelProvider>>>>,
    next_stream: Arc<AtomicU64>,
    streams: Arc<Mutex<BTreeMap<String, String>>>,
    next_subscriber: Arc<AtomicU64>,
    live_subscribers: SubscriberMap,
}

impl Default for ModelGateway {
    fn default() -> Self {
        Self {
            default_provider: Arc::new(Mutex::new(String::new())),
            providers: Arc::new(Mutex::new(BTreeMap::new())),
            next_stream: Arc::new(AtomicU64::new(0)),
            streams: Arc::new(Mutex::new(BTreeMap::new())),
            next_subscriber: Arc::new(AtomicU64::new(0)),
            live_subscribers: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }
}

impl ModelGateway {
    pub fn with_default_provider(default_provider: impl Into<String>) -> Self {
        Self {
            default_provider: Arc::new(Mutex::new(default_provider.into())),
            ..Self::default()
        }
    }

    pub fn register(&self, provider: Arc<dyn ModelProvider>) {
        self.providers
            .lock()
            .expect("model gateway mutex poisoned")
            .insert(provider.provider_id().to_string(), provider);
    }

    pub fn unregister(&self, provider_id: &str) -> bool {
        self.providers
            .lock()
            .expect("model gateway mutex poisoned")
            .remove(provider_id)
            .is_some()
    }

    pub fn set_default_provider(&self, provider_id: impl Into<String>) {
        *self
            .default_provider
            .lock()
            .expect("model gateway default_provider mutex poisoned") = provider_id.into();
    }

    pub fn default_provider(&self) -> String {
        self.default_provider
            .lock()
            .expect("model gateway default_provider mutex poisoned")
            .clone()
    }

    pub fn list_provider_ids(&self) -> Vec<String> {
        self.providers
            .lock()
            .expect("model gateway mutex poisoned")
            .keys()
            .cloned()
            .collect()
    }

    pub fn subscribe_live(&self, session_id: &str) -> ModelStreamSubscription {
        let subscriber_id = self.next_subscriber.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::channel();
        self.live_subscribers
            .lock()
            .expect("model live_subscribers mutex poisoned")
            .entry(session_id.to_owned())
            .or_default()
            .push((subscriber_id, tx));
        ModelStreamSubscription {
            session_id: session_id.to_owned(),
            subscriber_id,
            receiver: rx,
            subscribers: Arc::clone(&self.live_subscribers),
        }
    }

    fn publish_live(&self, session_id: &str, turn_id: Option<&str>, event: ModelStreamEvent) {
        let Ok(mut guard) = self.live_subscribers.lock() else {
            return;
        };
        let Some(entries) = guard.get_mut(session_id) else {
            return;
        };
        let live_event = LiveModelStreamEvent {
            session_id: session_id.to_owned(),
            turn_id: turn_id.map(str::to_owned),
            event,
        };
        entries.retain(|(_, sender)| sender.send(live_event.clone()).is_ok());
        if entries.is_empty() {
            guard.remove(session_id);
        }
    }

    pub fn generate(
        &self,
        request: AgentModelGenerateRequest,
    ) -> AgentResult<AgentModelGenerateResult> {
        let provider = self.provider(&request)?;
        provider.generate(request)
    }

    pub fn stream(&self, request: AgentModelStreamRequest) -> AgentResult<AgentModelStreamResult> {
        let generated = self.generate(request.request)?;
        Ok(self.store_stream(generated))
    }

    pub async fn generate_async(
        &self,
        request: AgentModelGenerateRequest,
    ) -> AgentResult<AgentModelGenerateResult> {
        let provider = self.provider(&request)?;
        provider.generate_async(request).await
    }

    pub async fn stream_async(
        &self,
        request: AgentModelStreamRequest,
    ) -> AgentResult<AgentModelStreamResult> {
        let provider = self.provider(&request.request)?;
        let session_id = request.request.session_id.clone();
        let turn_id = request.request.turn_id.clone();
        let gateway = self.clone();
        let sink: ModelStreamSink = Arc::new(move |event| {
            if let Some(session_id) = session_id.as_deref() {
                gateway.publish_live(session_id, turn_id.as_deref(), event);
            }
        });
        let generated = provider.stream_async(request.request, sink).await?;
        Ok(self.store_stream(generated))
    }

    pub fn read_stream(&self, stream: &mutsuki_agent_contracts::ResourceRef) -> Option<String> {
        self.streams
            .lock()
            .expect("model stream mutex poisoned")
            .get(&stream.resource_id.slot_id)
            .cloned()
    }

    pub fn health_snapshot(&self) -> ModelGatewayHealth {
        let default_provider = self.default_provider();
        let providers = self.providers.lock().expect("model gateway mutex poisoned");
        ModelGatewayHealth {
            ready: providers.contains_key(&default_provider),
            default_provider,
            providers: providers.keys().cloned().collect(),
        }
    }

    fn provider(&self, request: &AgentModelGenerateRequest) -> AgentResult<Arc<dyn ModelProvider>> {
        let provider_id = request
            .provider_hint
            .clone()
            .unwrap_or_else(|| self.default_provider());
        self.providers
            .lock()
            .expect("model gateway mutex poisoned")
            .get(&provider_id)
            .cloned()
            .ok_or_else(|| {
                AgentError::provider_unavailable(format!(
                    "model provider `{provider_id}` not registered"
                ))
            })
    }

    fn store_stream(&self, generated: AgentModelGenerateResult) -> AgentModelStreamResult {
        let stream_id = self.next_stream.fetch_add(1, Ordering::Relaxed) + 1;
        let slot = format!("stream-{stream_id}");
        self.streams
            .lock()
            .expect("model stream mutex poisoned")
            .insert(slot.clone(), generated.message.content.clone());
        AgentModelStreamResult {
            stream: stream_resource_ref(PLUGIN_ID, slot),
            message: generated.message,
            reasoning: generated.reasoning,
            stop_reason: generated.stop_reason,
            tool_calls: generated.tool_calls,
            usage: generated.usage,
            cost_microunits: generated.cost_microunits,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelGatewayHealth {
    pub default_provider: String,
    pub ready: bool,
    pub providers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpModelProviderOptions {
    pub provider_id: String,
    pub endpoint: String,
    pub default_model: String,
    pub timeout_ms: u64,
    pub max_retries: u8,
}

impl HttpModelProviderOptions {
    pub fn validate(&self) -> AgentResult<()> {
        if self.provider_id.trim().is_empty()
            || self.endpoint.trim().is_empty()
            || self.default_model.trim().is_empty()
        {
            return Err(AgentError::invalid_input(
                "provider_id, endpoint and default_model are required",
            ));
        }
        let endpoint = reqwest::Url::parse(&self.endpoint)
            .map_err(|error| AgentError::invalid_input(error.to_string()))?;
        let loopback = matches!(endpoint.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
        if endpoint.scheme() != "https" && !loopback {
            return Err(AgentError::invalid_input(
                "model endpoint must use https except for loopback tests",
            ));
        }
        if endpoint.username() != "" || endpoint.password().is_some() {
            return Err(AgentError::invalid_input(
                "model endpoint must not contain credentials",
            ));
        }
        if self.timeout_ms == 0 {
            return Err(AgentError::invalid_input("timeout_ms must be positive"));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct HttpModelProvider {
    options: HttpModelProviderOptions,
    api_key: Arc<SecretValue>,
    client: reqwest::Client,
}

impl std::fmt::Debug for HttpModelProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpModelProvider")
            .field("options", &self.options)
            .field("api_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl HttpModelProvider {
    pub fn new(options: HttpModelProviderOptions, api_key: impl Into<String>) -> AgentResult<Self> {
        options.validate()?;
        let api_key = api_key.into();
        if api_key.trim().is_empty() {
            return Err(AgentError::provider_unavailable(
                "model provider secret is missing",
            ));
        }
        mutsuki_agent_sdk::ensure_http_crypto_provider();
        let client = reqwest::Client::builder()
            .build()
            .map_err(|error| AgentError::provider_unavailable(error.to_string()))?;
        Ok(Self {
            options,
            api_key: Arc::new(SecretValue(api_key)),
            client,
        })
    }

    fn payload(&self, request: &AgentModelGenerateRequest) -> serde_json::Value {
        let model = if request.model.trim().is_empty() {
            self.options.default_model.clone()
        } else {
            request.model.clone()
        };
        serde_json::json!({
            "model": model,
            "messages": request.messages.iter().map(http_message_payload).collect::<Vec<_>>(),
            "stream": false,
            "temperature": request.temperature,
            "max_output_tokens": request.max_output_tokens,
        })
    }

    async fn request(
        &self,
        request: AgentModelGenerateRequest,
    ) -> AgentResult<AgentModelGenerateResult> {
        let payload = self.payload(&request);
        let attempts = self.options.max_retries.saturating_add(1);
        for attempt in 0..attempts {
            let send = self
                .client
                .post(&self.options.endpoint)
                .bearer_auth(self.api_key.expose())
                .json(&payload)
                .send();
            let response = tokio::time::timeout(
                std::time::Duration::from_millis(self.options.timeout_ms),
                send,
            )
            .await;
            match response {
                Err(_) if attempt + 1 < attempts => continue,
                Err(_) => {
                    return Err(AgentError::new(
                        "agent.model.timeout",
                        "model request timed out",
                    ));
                }
                Ok(Err(_)) if attempt + 1 < attempts => continue,
                Ok(Err(error)) => {
                    return Err(AgentError::provider_unavailable(format!(
                        "model transport failed: {}",
                        transport_error_kind(&error)
                    )));
                }
                Ok(Ok(response)) if response.status().is_success() => {
                    let body: serde_json::Value = response.json().await.map_err(|error| {
                        AgentError::new("agent.model.invalid_response", error.to_string())
                    })?;
                    return parse_http_result(body);
                }
                Ok(Ok(response))
                    if (response.status().as_u16() == 429
                        || response.status().is_server_error())
                        && attempt + 1 < attempts =>
                {
                    continue;
                }
                Ok(Ok(response)) => {
                    return Err(AgentError::new(
                        "agent.model.http_status",
                        format!(
                            "model endpoint returned HTTP {}",
                            response.status().as_u16()
                        ),
                    ));
                }
            }
        }
        Err(AgentError::provider_unavailable("model retry exhausted"))
    }
}

fn http_message_payload(message: &AgentMessage) -> serde_json::Value {
    let role = match message.role {
        AgentRole::System => "system",
        AgentRole::User => "user",
        AgentRole::Assistant => "assistant",
        AgentRole::Tool => "tool",
    };
    let mut payload = serde_json::Map::from_iter([
        ("role".into(), serde_json::Value::String(role.into())),
        (
            "content".into(),
            serde_json::Value::String(message.content.clone()),
        ),
    ]);
    if let Some(name) = &message.name {
        payload.insert("name".into(), serde_json::Value::String(name.clone()));
    }
    if message.role == AgentRole::Assistant
        && let Some(tool_calls) = message
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("tool_calls"))
            .and_then(|calls| serde_json::from_value::<Vec<AgentToolCall>>(calls.clone()).ok())
    {
        payload.insert(
            "tool_calls".into(),
            serde_json::Value::Array(
                tool_calls
                    .into_iter()
                    .map(|call| {
                        serde_json::json!({
                            "id": call.call_id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": call.input.to_string(),
                            }
                        })
                    })
                    .collect(),
            ),
        );
    }
    if message.role == AgentRole::Tool
        && let Some(call_id) = message
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("call_id"))
            .and_then(serde_json::Value::as_str)
    {
        payload.insert(
            "tool_call_id".into(),
            serde_json::Value::String(call_id.into()),
        );
    }
    serde_json::Value::Object(payload)
}

impl ModelProvider for HttpModelProvider {
    fn provider_id(&self) -> &str {
        &self.options.provider_id
    }

    fn generate(
        &self,
        _request: AgentModelGenerateRequest,
    ) -> AgentResult<AgentModelGenerateResult> {
        Err(AgentError::new(
            "agent.model.effect_runner_required",
            "HTTP Model Providers may only execute in the ModelGateway async effect handler",
        ))
    }

    fn generate_async(&self, request: AgentModelGenerateRequest) -> ModelProviderFuture {
        let provider = self.clone();
        Box::pin(async move { provider.request(request).await })
    }
}

struct SecretValue(String);

impl SecretValue {
    fn expose(&self) -> &str {
        &self.0
    }
}

fn transport_error_kind(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else {
        "request"
    }
}

fn parse_http_result(body: serde_json::Value) -> AgentResult<AgentModelGenerateResult> {
    let content = body
        .pointer("/choices/0/message/content")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let tool_calls = body
        .pointer("/choices/0/message/tool_calls")
        .and_then(serde_json::Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .map(|call| {
                    let call_id = call
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| {
                            AgentError::new(
                                "agent.model.invalid_response",
                                "tool call is missing id",
                            )
                        })?;
                    let name = call
                        .pointer("/function/name")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| {
                            AgentError::new(
                                "agent.model.invalid_response",
                                "tool call is missing function.name",
                            )
                        })?;
                    let arguments = call
                        .pointer("/function/arguments")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    let input = match arguments {
                        serde_json::Value::String(arguments) => serde_json::from_str(&arguments)
                            .map_err(|error| {
                                AgentError::new(
                                    "agent.model.invalid_response",
                                    format!("tool call arguments are invalid JSON: {error}"),
                                )
                            })?,
                        value => value,
                    };
                    Ok(AgentToolCall {
                        call_id: call_id.into(),
                        name: name.into(),
                        input,
                    })
                })
                .collect::<AgentResult<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
    if content.is_empty() && tool_calls.is_empty() {
        return Err(AgentError::new(
            "agent.model.invalid_response",
            "response contains neither message content nor tool calls",
        ));
    }
    let stop_reason = match body
        .pointer("/choices/0/finish_reason")
        .and_then(serde_json::Value::as_str)
    {
        Some("tool_calls") => AgentModelStopReason::ToolCalls,
        Some("length") => AgentModelStopReason::Length,
        Some("content_filter") => AgentModelStopReason::ContentFilter,
        Some("stop") | None => AgentModelStopReason::Stop,
        Some(_) => AgentModelStopReason::Other,
    };
    let usage = AgentUsage {
        input_tokens: body
            .pointer("/usage/prompt_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
        output_tokens: body
            .pointer("/usage/completion_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
        total_tokens: body
            .pointer("/usage/total_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
    };
    Ok(AgentModelGenerateResult {
        message: AgentMessage::assistant(content),
        reasoning: None,
        stop_reason,
        tool_calls,
        usage,
        cost_microunits: 0,
        raw: None,
        output_resource: None,
    })
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use mutsuki_agent_adapter_api::{ModelAdapterFuture, ModelStreamFuture};
    use mutsuki_agent_contracts::{
        CredentialRef, ModelCapability, ModelProtocolAdapterDescriptor, ModelStreamEvent,
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn production_gateway_has_no_implicit_provider() {
        let gateway = ModelGateway::default();
        let health = gateway.health_snapshot();
        assert!(!health.ready);
        assert!(health.providers.is_empty());
    }

    #[derive(Clone)]
    struct RecordingAdapter {
        descriptor: ModelProtocolAdapterDescriptor,
        request: Arc<Mutex<Option<ModelGenerateRequest>>>,
    }

    impl ModelProtocolAdapter for RecordingAdapter {
        fn descriptor(&self) -> &ModelProtocolAdapterDescriptor {
            &self.descriptor
        }

        fn generate(
            &self,
            _provider: ProviderInstanceDescriptor,
            request: ModelGenerateRequest,
        ) -> ModelAdapterFuture {
            *self.request.lock().unwrap() = Some(request);
            Box::pin(async {
                Ok(AgentModelGenerateResult {
                    message: AgentMessage::assistant("adapter response"),
                    reasoning: None,
                    stop_reason: AgentModelStopReason::Stop,
                    tool_calls: Vec::new(),
                    usage: AgentUsage::default(),
                    cost_microunits: 0,
                    raw: None,
                    output_resource: None,
                })
            })
        }

        fn stream(
            &self,
            _provider: ProviderInstanceDescriptor,
            _request: ModelGenerateRequest,
        ) -> ModelStreamFuture {
            Box::pin(async { Ok(Vec::<ModelStreamEvent>::new()) })
        }
    }

    #[tokio::test]
    async fn adapter_backed_provider_runs_only_in_effect_path_and_forwards_tools() {
        let recorded = Arc::new(Mutex::new(None));
        let adapter: Arc<dyn ModelProtocolAdapter> = Arc::new(RecordingAdapter {
            descriptor: ModelProtocolAdapterDescriptor {
                adapter_id: "recording".into(),
                protocol: "test.recording".into(),
                version: "1".into(),
                runner_id: "test.recording.runner".into(),
                capability: ModelCapability {
                    tools: true,
                    ..ModelCapability::default()
                },
            },
            request: recorded.clone(),
        });
        let provider = AdapterBackedModelProvider::new(
            ProviderInstanceDescriptor {
                provider_id: "recording-provider".into(),
                adapter_id: "recording".into(),
                endpoint: "https://example.invalid".into(),
                credential: CredentialRef {
                    credential_id: "credential".into(),
                    revision: 1,
                },
                models: BTreeMap::from([("model".into(), ModelCapability::default())]),
                headers: BTreeMap::new(),
                compatibility: BTreeMap::new(),
                remote_execution_allowed: true,
            },
            adapter,
            vec![AgentToolDescriptor::new("echo", "test.echo@1", "echo")],
        )
        .unwrap();
        let request = AgentModelGenerateRequest {
            model: "model".into(),
            messages: vec![AgentMessage::user("hello")],
            temperature: None,
            max_output_tokens: None,
            provider_hint: None,
            metadata: Some(serde_json::json!({"reasoningEffort": "high"})),
            result_protocol_id: None,
            result_context: None,
            session_id: None,
            turn_id: None,
            tools: Vec::new(),
            tools_explicit: false,
            cache_policy: None,
        };

        assert_eq!(
            provider.generate(request.clone()).unwrap_err().code,
            "agent.model.effect_runner_required"
        );
        let generated = provider.generate_async(request).await.unwrap();
        assert_eq!(generated.message.content, "adapter response");
        let forwarded = recorded.lock().unwrap().clone().unwrap();
        assert_eq!(forwarded.tools.len(), 1);
        assert_eq!(forwarded.tools[0].name, "echo");
        assert_eq!(forwarded.reasoning, Some(serde_json::json!("high")));
    }

    #[test]
    fn adapter_backed_provider_rejects_mismatched_adapter_identity() {
        let adapter: Arc<dyn ModelProtocolAdapter> = Arc::new(RecordingAdapter {
            descriptor: ModelProtocolAdapterDescriptor {
                adapter_id: "recording".into(),
                protocol: "test.recording".into(),
                version: "1".into(),
                runner_id: "test.recording.runner".into(),
                capability: ModelCapability::default(),
            },
            request: Arc::new(Mutex::new(None)),
        });
        let error = match AdapterBackedModelProvider::new(
            ProviderInstanceDescriptor {
                provider_id: "provider".into(),
                adapter_id: "different".into(),
                endpoint: "https://example.invalid".into(),
                credential: CredentialRef {
                    credential_id: "credential".into(),
                    revision: 1,
                },
                models: BTreeMap::new(),
                headers: BTreeMap::new(),
                compatibility: BTreeMap::new(),
                remote_execution_allowed: true,
            },
            adapter,
            Vec::new(),
        ) {
            Ok(_) => panic!("mismatched adapter identity was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.code, "agent.invalid_input");
    }

    #[test]
    fn http_result_preserves_typed_tool_call_and_usage() {
        let result = parse_http_result(serde_json::json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "content": null,
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {
                            "name": "echo",
                            "arguments": "{\"value\":\"ping\"}"
                        }
                    }]
                }
            }],
            "usage": {"prompt_tokens": 4, "completion_tokens": 3, "total_tokens": 7}
        }))
        .unwrap();

        assert_eq!(result.stop_reason, AgentModelStopReason::ToolCalls);
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].call_id, "call-1");
        assert_eq!(result.tool_calls[0].name, "echo");
        assert_eq!(
            result.tool_calls[0].input,
            serde_json::json!({"value": "ping"})
        );
        assert_eq!(result.usage.total_tokens, 7);
    }

    #[tokio::test]
    async fn http_provider_retries_once_and_redacts_secret() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = attempts.clone();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut request = [0_u8; 4096];
                let read = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains("authorization: bearer test_secret")
                );
                let attempt = server_attempts.fetch_add(1, Ordering::SeqCst);
                let (status, body) = if attempt == 0 {
                    ("500 Internal Server Error", "{}".to_string())
                } else {
                    (
                        "200 OK",
                        serde_json::json!({
                            "choices": [{"message": {"content": "real response"}}],
                            "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}
                        })
                        .to_string(),
                    )
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let provider = HttpModelProvider::new(
            HttpModelProviderOptions {
                provider_id: "http".into(),
                endpoint: format!("http://{address}/generate"),
                default_model: "test".into(),
                timeout_ms: 1_000,
                max_retries: 1,
            },
            "TEST_SECRET",
        )
        .unwrap();
        assert!(!format!("{provider:?}").contains("TEST_SECRET"));

        let result = provider
            .generate_async(AgentModelGenerateRequest {
                model: "test".into(),
                messages: vec![AgentMessage::user("hello")],
                temperature: None,
                max_output_tokens: None,
                provider_hint: Some("http".into()),
                metadata: None,
                result_protocol_id: None,
                result_context: None,
                session_id: None,
                turn_id: None,
                tools: Vec::new(),
                tools_explicit: false,
                cache_policy: None,
            })
            .await
            .unwrap();

        assert_eq!(result.message.content, "real response");
        assert_eq!(result.usage.total_tokens, 5);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn http_provider_times_out_without_unbounded_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });
        let provider = HttpModelProvider::new(
            HttpModelProviderOptions {
                provider_id: "http".into(),
                endpoint: format!("http://{address}/generate"),
                default_model: "test".into(),
                timeout_ms: 20,
                max_retries: 0,
            },
            "TEST_SECRET",
        )
        .unwrap();
        let error = provider
            .generate_async(AgentModelGenerateRequest {
                model: "test".into(),
                messages: vec![AgentMessage::user("hello")],
                temperature: None,
                max_output_tokens: None,
                provider_hint: Some("http".into()),
                metadata: None,
                result_protocol_id: None,
                result_context: None,
                session_id: None,
                turn_id: None,
                tools: Vec::new(),
                tools_explicit: false,
                cache_policy: None,
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, "agent.model.timeout");
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_provider_future_is_cancellable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            accepted_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        let provider = HttpModelProvider::new(
            HttpModelProviderOptions {
                provider_id: "http".into(),
                endpoint: format!("http://{address}/generate"),
                default_model: "test".into(),
                timeout_ms: 5_000,
                max_retries: 2,
            },
            "TEST_SECRET",
        )
        .unwrap();
        let task = tokio::spawn(async move {
            provider
                .generate_async(AgentModelGenerateRequest {
                    model: "test".into(),
                    messages: vec![AgentMessage::user("cancel")],
                    temperature: None,
                    max_output_tokens: None,
                    provider_hint: Some("http".into()),
                    metadata: None,
                    result_protocol_id: None,
                    result_context: None,
                    session_id: None,
                    turn_id: None,
                    tools: Vec::new(),
                    tools_explicit: false,
                    cache_policy: None,
                })
                .await
        });
        accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn http_provider_maps_non_retryable_status_without_secret() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .unwrap();
        });
        let provider = HttpModelProvider::new(
            HttpModelProviderOptions {
                provider_id: "http".into(),
                endpoint: format!("http://{address}/generate"),
                default_model: "test".into(),
                timeout_ms: 1_000,
                max_retries: 2,
            },
            "TEST_SECRET",
        )
        .unwrap();
        let error = provider
            .generate_async(AgentModelGenerateRequest {
                model: "test".into(),
                messages: vec![AgentMessage::user("bad")],
                temperature: None,
                max_output_tokens: None,
                provider_hint: Some("http".into()),
                metadata: None,
                result_protocol_id: None,
                result_context: None,
                session_id: None,
                turn_id: None,
                tools: Vec::new(),
                tools_explicit: false,
                cache_policy: None,
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, "agent.model.http_status");
        assert!(!error.message.contains("TEST_SECRET"));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn gateway_supports_hot_default_switch_unregister_and_live_stream_subscription() {
        let gateway = ModelGateway::with_default_provider("p1");
        let recorded = Arc::new(Mutex::new(None));
        let adapter: Arc<dyn ModelProtocolAdapter> = Arc::new(RecordingAdapter {
            descriptor: ModelProtocolAdapterDescriptor {
                adapter_id: "recording".into(),
                protocol: "test.recording".into(),
                version: "1".into(),
                runner_id: "test.recording.runner".into(),
                capability: ModelCapability {
                    streaming: true,
                    tools: true,
                    ..ModelCapability::default()
                },
            },
            request: recorded.clone(),
        });
        let p1 = AdapterBackedModelProvider::new(
            ProviderInstanceDescriptor {
                provider_id: "p1".into(),
                adapter_id: "recording".into(),
                endpoint: "https://example.invalid".into(),
                credential: CredentialRef {
                    credential_id: "cred".into(),
                    revision: 1,
                },
                models: BTreeMap::from([("m1".into(), ModelCapability::default())]),
                headers: BTreeMap::new(),
                compatibility: BTreeMap::new(),
                remote_execution_allowed: true,
            },
            Arc::clone(&adapter),
            vec![AgentToolDescriptor::new("boot_tool", "test.boot@1", "boot")],
        )
        .unwrap();
        let p2 = AdapterBackedModelProvider::new(
            ProviderInstanceDescriptor {
                provider_id: "p2".into(),
                adapter_id: "recording".into(),
                endpoint: "https://example.invalid".into(),
                credential: CredentialRef {
                    credential_id: "cred".into(),
                    revision: 1,
                },
                models: BTreeMap::from([("m2".into(), ModelCapability::default())]),
                headers: BTreeMap::new(),
                compatibility: BTreeMap::new(),
                remote_execution_allowed: true,
            },
            adapter,
            vec![AgentToolDescriptor::new("boot_tool", "test.boot@1", "boot")],
        )
        .unwrap();

        gateway.register(Arc::new(p1));
        gateway.register(Arc::new(p2));
        assert_eq!(gateway.list_provider_ids(), vec!["p1", "p2"]);

        gateway.set_default_provider("p2");
        assert_eq!(gateway.default_provider(), "p2");
        assert!(gateway.unregister("p1"));
        assert_eq!(gateway.list_provider_ids(), vec!["p2"]);

        let sub = gateway.subscribe_live("sess-live");
        let mut req = AgentModelGenerateRequest::new("m2", vec![AgentMessage::user("hi")]);
        req.session_id = Some("sess-live".into());
        req.turn_id = Some("turn-live".into());
        req.tools = vec![AgentToolDescriptor::new(
            "profile_tool",
            "test.profile@1",
            "profile",
        )];
        let res = gateway
            .stream_async(AgentModelStreamRequest { request: req })
            .await
            .unwrap();
        assert_eq!(res.message.content, "adapter response");

        let captured = recorded.lock().unwrap().take().unwrap();
        assert_eq!(captured.tools.len(), 1);
        assert_eq!(captured.tools[0].name, "profile_tool");

        let first = sub.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(first.session_id, "sess-live");
        assert_eq!(first.turn_id.as_deref(), Some("turn-live"));
        assert!(matches!(
            first.event,
            ModelStreamEvent::MessageDelta { text, .. } if text == "adapter response"
        ));
    }

    #[tokio::test]
    async fn adapter_backed_provider_preserves_explicit_empty_tools_and_keeps_legacy_fallback() {
        let recorded = Arc::new(Mutex::new(None));
        let adapter: Arc<dyn ModelProtocolAdapter> = Arc::new(RecordingAdapter {
            descriptor: ModelProtocolAdapterDescriptor {
                adapter_id: "recording".into(),
                protocol: "recording".into(),
                version: "1".into(),
                runner_id: "recording.runner".into(),
                capability: ModelCapability::default(),
            },
            request: Arc::clone(&recorded),
        });
        let provider = AdapterBackedModelProvider::new(
            ProviderInstanceDescriptor {
                provider_id: "p-explicit-tools".into(),
                adapter_id: "recording".into(),
                endpoint: "https://example.invalid".into(),
                credential: CredentialRef {
                    credential_id: "cred".into(),
                    revision: 1,
                },
                models: BTreeMap::from([("model".into(), ModelCapability::default())]),
                headers: BTreeMap::new(),
                compatibility: BTreeMap::new(),
                remote_execution_allowed: true,
            },
            adapter,
            vec![AgentToolDescriptor::new("boot_tool", "test.boot@1", "boot")],
        )
        .unwrap();

        let mut explicit_empty =
            AgentModelGenerateRequest::new("model", vec![AgentMessage::user("hi")]);
        explicit_empty.tools = Vec::new();
        explicit_empty.tools_explicit = true;
        provider.generate_async(explicit_empty).await.unwrap();
        let captured = recorded.lock().unwrap().take().unwrap();
        assert!(
            captured.tools.is_empty(),
            "explicit empty tool list must not fall back to provider boot tools"
        );

        let legacy_unspecified =
            AgentModelGenerateRequest::new("model", vec![AgentMessage::user("hi")]);
        provider.generate_async(legacy_unspecified).await.unwrap();
        let captured = recorded.lock().unwrap().take().unwrap();
        assert_eq!(captured.tools.len(), 1);
        assert_eq!(captured.tools[0].name, "boot_tool");
    }
}
