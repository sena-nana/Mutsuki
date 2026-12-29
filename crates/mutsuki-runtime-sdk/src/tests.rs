use super::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use mutsuki_runtime_contracts::TaskBatch;
use mutsuki_runtime_contracts::{
    ArtifactType, BridgeDescriptor, CodecDescriptor, ContractSurface, ContractSurfaceKind,
    DomainEvent, HostExtensionDescriptor, HostExtensionKind, LifecyclePolicy, PermissionGrant,
    PluginArtifact, PluginBackendDescriptor, PluginDeploymentKind, ProtocolClass,
    ResourceAccessMode, ResourceRequirement, ResourceSlice, RunnerBatchCapability,
    RunnerPayloadCapability, RuntimeCapabilityGraph, RuntimeEvent, RuntimeEventKind,
    RuntimeLoadPlan, RuntimeProfileMode, SchedulerPolicyDescriptor, WorkflowDescriptor,
};
use mutsuki_runtime_contracts::{
    BatchPayload, ColumnPayload, ExecutionClass, InvocationMode, PayloadLayout, ProtocolId,
    RunnerConcurrency, RunnerPurity, RuntimeError, SurfaceId, TaskId, TaskLeaseId,
};
use serde::Deserialize;
use serde_json::json;

struct ChildWork;

impl SdkProtocol for ChildWork {
    const PROTOCOL_ID: &'static str = "child.work";
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct ChildOutput {
    from: String,
}

impl SdkProtocolOutput for ChildWork {
    type Output = ChildOutput;
}

struct ParentWork;

impl SdkProtocol for ParentWork {
    const PROTOCOL_ID: &'static str = "parent.work";
}

#[test]
#[allow(clippy::result_large_err)]
fn batch_entry_mapping_uses_payload_index_and_rejects_task_id_mismatch() {
    let ctx = RunnerContext::new(1, 1, "executor", Some("lease-1"), "invocation");
    let mut batch = single_entry_batch(&ctx, Task::new("task-a", "sim.work", json!({})));
    batch.entries[0].task_id = "task-b".into();
    let mut invoked = false;

    let completion = map_work_batch_entries(&batch, |_task| {
        invoked = true;
        Ok(RunnerResult::completed("task-a"))
    })
    .unwrap();

    assert!(!invoked);
    assert_eq!(completion.results.len(), 1);
    assert_eq!(
        completion.results[0].error.as_ref().unwrap().code,
        mutsuki_runtime_contracts::ERR_TASK_CLAIM_CONFLICT
    );
}

fn sdk_resource_ref(ref_id: &str) -> ResourceRef {
    ResourceRef {
        resource_id: ResourceId {
            kind_id: "blob".into(),
            slot_id: ref_id.into(),
            generation: 1,
            version: 1,
        },
        ref_id: ref_id.into(),
        semantic: ResourceSemantic::FrozenValue,
        provider_id: "mutsuki.std.resource.memory".into(),
        resource_kind: "blob".into(),
        schema: "bytes.v1".into(),
        version: 1,
        generation: 1,
        access: ResourceAccess::ProviderRpc {
            provider_id: "mutsuki.std.resource.memory".into(),
            method: "read".into(),
        },
        size_hint: Some(4),
        content_hash: None,
        seal_state: ResourceSealState::Sealed,
        lifetime: ResourceLifetime::Persistent,
        lease: None,
    }
}

#[derive(mutsuki_runtime_sdk::SdkProtocol)]
#[mutsuki(protocol_id = "macro.echo", version = "1.0.0")]
struct MacroEchoInput;

#[derive(mutsuki_runtime_sdk::ResourceKind)]
#[mutsuki(
    kind_id = "macro.text_buffer",
    semantic = "cow_versioned_state",
    schema = "macro.text_buffer.v1",
    provider_id = "macro.provider",
    operations("collect", "patch")
)]
struct MacroTextBuffer;

#[mutsuki_runtime_sdk::mutsuki_runner(
    runner_id = "macro.echo.runner",
    plugin_id = "macro.plugin",
    accepts(MacroEchoInput),
    requires(MacroEchoInput),
    purity = "pure",
    execution_class = "cpu"
)]
async fn macro_echo(ctx: AsyncRunnerContext, task: Task) -> RuntimeResult<RunnerResult> {
    ctx.call::<MacroEchoInput>(json!({"from": task.task_id}))
        .await?;
    Ok(RunnerResult::completed(task.task_id))
}

fn async_descriptor() -> RunnerDescriptor {
    RunnerDescriptor {
        runner_id: "async.runner".into(),
        plugin_id: "plugin-a".into(),
        plugin_generation: 1,
        accepted_protocol_ids: vec!["parent.work".into()],
        purity: RunnerPurity::Pure,
        execution_class: ExecutionClass::Cpu,
        invocation_mode: InvocationMode::AsyncReentrant,
        concurrency: RunnerConcurrency::Reentrant {
            max_inflight_batches: 4,
            max_inflight_entries: 64,
        },
        input_schema: json!({}),
        output_schema: json!({}),
        batch: Default::default(),
        payload: Default::default(),
        resources: Default::default(),
        ordering: Default::default(),
        control: Default::default(),
        metadata: BTreeMap::new(),
        contract_surfaces: vec![
            "runner:async.runner".into(),
            "requires:task_protocol:child.work".into(),
            "requires:task_protocol:parent.work".into(),
        ],
    }
}

struct ManualClient {
    outcomes: Mutex<HashMap<TaskId, TaskOutcome>>,
}

impl crate::TaskSubmitter for ManualClient {
    fn submit_batch(&self, batch: TaskBatch) -> RuntimeResult<Vec<TaskHandle>> {
        Ok(batch
            .tasks
            .into_iter()
            .map(|task| TaskHandle {
                task_id: task.task_id,
                protocol_id: task.protocol_id,
                target_binding_id: task.target_binding_id,
                cancel_policy: CancelPolicy::Cascade,
                trace_id: task.trace_id,
                correlation_id: task.correlation_id,
            })
            .collect())
    }

    fn task_outcome(&self, handle: &TaskHandle) -> RuntimeResult<Option<TaskOutcome>> {
        Ok(self
            .outcomes
            .lock()
            .expect("outcomes mutex poisoned")
            .get(&handle.task_id)
            .cloned())
    }

    // A fake without cancellation state: accepting the request is all it can do.
    fn cancel_task(&self, _handle: &TaskHandle) -> crate::RuntimeResult<()> {
        Ok(())
    }
}

impl crate::RuntimeClient for ManualClient {}

#[test]
fn task_handle_future_polls_until_outcome() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let handle = TaskHandle {
        task_id: "task-1".into(),
        protocol_id: "child.work".into(),
        target_binding_id: None,
        cancel_policy: CancelPolicy::Cascade,
        trace_id: None,
        correlation_id: None,
    };
    let mut future = std::pin::pin!(TaskHandleFuture::new(client.clone(), handle));
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);

    assert!(future.as_mut().poll(&mut cx).is_pending());
    client
        .outcomes
        .lock()
        .expect("outcomes mutex poisoned")
        .insert(
            "task-1".into(),
            TaskOutcome::Completed {
                task_id: "task-1".into(),
                output: None,
                output_ref: Some("value:1".into()),
            },
        );

    assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
}

fn sample_handle(protocol_id: &str) -> TaskHandle {
    TaskHandle {
        task_id: "task-1".into(),
        protocol_id: protocol_id.into(),
        target_binding_id: None,
        cancel_policy: CancelPolicy::Cascade,
        trace_id: None,
        correlation_id: None,
    }
}

#[test]
fn typed_task_handle_rejects_protocol_mismatch() {
    let error =
        TypedTaskHandle::<ChildWork>::try_from_handle(sample_handle("other.work")).unwrap_err();
    assert_eq!(error.error().code, "task.protocol_mismatch");
    assert_eq!(error.error().source, "runtime.sdk");

    let handle =
        TypedTaskHandle::<ChildWork>::try_from_handle(sample_handle("child.work")).unwrap();
    assert_eq!(handle.as_handle().protocol_id, ChildWork::PROTOCOL_ID);
}

#[test]
fn typed_task_outcome_decodes_completed_json_output() {
    let outcome = TypedTaskOutcome::<ChildWork>::from_outcome(TaskOutcome::Completed {
        task_id: "task-1".into(),
        output: Some(json!({"from": "parent-1"})),
        output_ref: None,
    });
    assert_eq!(
        outcome.decode::<ChildOutput>().unwrap(),
        ChildOutput {
            from: "parent-1".into()
        }
    );
    assert_eq!(
        outcome.decode_output().unwrap(),
        ChildOutput {
            from: "parent-1".into()
        }
    );
}

#[test]
fn typed_task_outcome_decode_fails_for_failed_and_cancelled() {
    let failed = TypedTaskOutcome::<ChildWork>::from_outcome(TaskOutcome::Failed {
        task_id: "task-1".into(),
        error: RuntimeError::new("child.failed", "runtime.test", "task.outcome.task-1"),
    });
    let cancelled = TypedTaskOutcome::<ChildWork>::from_outcome(TaskOutcome::Cancelled {
        task_id: "task-1".into(),
        reason: Some("parent cancelled".into()),
    });
    let missing_output = TypedTaskOutcome::<ChildWork>::from_outcome(TaskOutcome::Completed {
        task_id: "task-1".into(),
        output: None,
        output_ref: None,
    });

    assert_eq!(
        failed.decode::<ChildOutput>().unwrap_err().error().code,
        "child.failed"
    );
    assert_eq!(
        cancelled.decode::<ChildOutput>().unwrap_err().error().code,
        "sdk.decode_failed"
    );
    assert_eq!(
        missing_output
            .decode::<ChildOutput>()
            .unwrap_err()
            .error()
            .code,
        "sdk.decode_failed"
    );
    assert_eq!(
        failed.decode_output().unwrap_err().error().source,
        "runtime.test"
    );
}

#[test]
fn task_await_runner_adapter_suspends_and_resumes_call() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let descriptor = async_descriptor();
    let mut adapter = TaskAwaitRunnerAdapter::new(
        descriptor,
        client.clone(),
        Box::new(|ctx, task| {
            Box::pin(async move {
                let outcome = ctx.call::<ChildWork>(json!({"from": task.task_id})).await?;
                match outcome.into_outcome() {
                    TaskOutcome::Completed { .. } => Ok(RunnerResult::completed(task.task_id)),
                    TaskOutcome::Failed { error, .. } => {
                        Err(mutsuki_runtime_core::RuntimeFailure::new(error))
                    }
                    _ => Err(mutsuki_runtime_core::RuntimeFailure::new(
                        RuntimeError::new(
                            "task.await_unexpected_outcome",
                            "runtime.sdk",
                            "sdk.test",
                        ),
                    )),
                }
            })
        }),
    );

    let first = adapter
        .run_one_for_test(
            RunnerContext::new(1, 1, "executor:test", Some("lease:test"), "invocation:test"),
            Task::new("parent-1", "parent.work", json!({})),
        )
        .unwrap();

    assert_eq!(first.status, RunnerStatus::Waiting);
    assert_eq!(first.tasks[0].task_id, "parent-1:call:1");
    client
        .outcomes
        .lock()
        .expect("outcomes mutex poisoned")
        .insert(
            "parent-1:call:1".into(),
            TaskOutcome::Completed {
                task_id: "parent-1:call:1".into(),
                output: None,
                output_ref: None,
            },
        );

    let second = adapter
        .run_one_for_test(
            RunnerContext::new(
                1,
                2,
                "executor:test",
                Some("lease:test-2"),
                "invocation:test-2",
            ),
            Task::new("parent-1", "parent.work", json!({})),
        )
        .unwrap();

    assert_eq!(second.status, RunnerStatus::Completed);
}

#[test]
fn task_await_runner_adapter_submits_independent_calls_as_one_batch() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let mut adapter = TaskAwaitRunnerAdapter::new(
        async_descriptor(),
        client.clone(),
        Box::new(|ctx, task| {
            Box::pin(async move {
                let outcomes = ctx
                    .call_batch::<ChildWork, _>([
                        json!({"index": 0}),
                        json!({"index": 1}),
                        json!({"index": 2}),
                    ])
                    .await?;
                assert_eq!(outcomes.len(), 3);
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    );
    let context = |step| {
        RunnerContext::new(
            1,
            step,
            "executor:test",
            Some(TaskLeaseId::from(format!("lease:test:{step}"))),
            format!("invocation:test:{step}"),
        )
    };

    let first = adapter
        .run_one_for_test(
            context(1),
            Task::new("parent-batch", "parent.work", json!({})),
        )
        .unwrap();
    assert_eq!(first.status, RunnerStatus::Waiting);
    assert_eq!(first.tasks.len(), 3);
    assert_eq!(
        first
            .tasks
            .iter()
            .map(|task| task.task_id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "parent-batch:call:1",
            "parent-batch:call:2",
            "parent-batch:call:3"
        ]
    );

    let mut outcomes = client.outcomes.lock().expect("outcomes mutex poisoned");
    for index in 1..=3 {
        let task_id = TaskId::from(format!("parent-batch:call:{index}"));
        outcomes.insert(
            task_id.clone(),
            TaskOutcome::Completed {
                task_id,
                output: None,
                output_ref: None,
            },
        );
    }
    drop(outcomes);

    let second = adapter
        .run_one_for_test(
            context(2),
            Task::new("parent-batch", "parent.work", json!({})),
        )
        .unwrap();
    assert_eq!(second.status, RunnerStatus::Completed);
}

#[test]
fn cancel_drops_the_future_of_one_task_or_of_a_whole_invocation() {
    let held = Arc::new(());
    let kept = held.clone();
    let mut adapter = TaskAwaitRunnerAdapter::new(
        async_descriptor(),
        Arc::new(ManualClient {
            outcomes: Mutex::new(HashMap::new()),
        }),
        Box::new(move |ctx, task| {
            let kept = kept.clone();
            Box::pin(async move {
                ctx.call::<ChildWork>(json!({})).await?;
                drop(kept);
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    );
    let futures = || Arc::strong_count(&held) - 2;
    for (invocation, task) in [
        ("batch-1", "a"),
        ("batch-1", "b"),
        ("batch-1", "c"),
        ("batch-2", "d"),
    ] {
        let ctx = RunnerContext::new(1, 1, "executor:test", Some("lease:test"), invocation);
        adapter
            .run_one_for_test(ctx, Task::new(task, "parent.work", json!({})))
            .unwrap();
    }
    assert_eq!(futures(), 4);

    adapter.cancel("a").unwrap();
    assert_eq!(futures(), 3);
    adapter.cancel("batch-1").unwrap();
    assert_eq!(futures(), 1);
}

#[test]
fn task_await_runner_adapter_cancel_removes_invocation_by_invocation_id() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let descriptor = async_descriptor();
    let mut adapter = TaskAwaitRunnerAdapter::new(
        descriptor,
        client.clone(),
        Box::new(|ctx, task| {
            Box::pin(async move {
                ctx.call::<ChildWork>(json!({"from": task.task_id})).await?;
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    );

    let first = adapter
        .run_one_for_test(
            RunnerContext::new(1, 1, "executor:test", Some("lease:test"), "invocation:one"),
            Task::new("parent-1", "parent.work", json!({})),
        )
        .unwrap();

    assert_eq!(first.status, RunnerStatus::Waiting);
    client
        .outcomes
        .lock()
        .expect("outcomes mutex poisoned")
        .insert(
            "parent-1:call:1".into(),
            TaskOutcome::Completed {
                task_id: "parent-1:call:1".into(),
                output: None,
                output_ref: None,
            },
        );

    adapter.cancel("invocation:one").unwrap();
    let second = adapter
        .run_one_for_test(
            RunnerContext::new(
                1,
                2,
                "executor:test",
                Some("lease:test-2"),
                "invocation:two",
            ),
            Task::new("parent-1", "parent.work", json!({})),
        )
        .unwrap();

    assert_eq!(second.status, RunnerStatus::Waiting);
    assert_eq!(second.tasks[0].task_id, "parent-1:call:1");
}

#[test]
fn task_await_runner_adapter_emits_generic_child_task_with_trace_context() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let descriptor = async_descriptor();
    let mut adapter = TaskAwaitRunnerAdapter::new(
        descriptor,
        client,
        Box::new(|ctx, task| {
            Box::pin(async move {
                ctx.call::<ChildWork>(json!({"from": task.task_id})).await?;
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    );
    let mut task = Task::new("parent-1", "parent.work", json!({}));
    task.trace_id = Some("trace-1".into());
    task.correlation_id = Some("corr-1".into());

    let first = adapter
        .run_one_for_test(
            RunnerContext::new(1, 1, "executor:test", Some("lease:test"), "invocation:test"),
            task,
        )
        .unwrap();

    assert_eq!(first.status, RunnerStatus::Waiting);
    assert_eq!(first.tasks[0].protocol_id, "child.work");
    assert_eq!(
        first.tasks[0].trace_id.as_ref().map(|id| id.as_str()),
        Some("trace-1")
    );
    assert_eq!(first.tasks[0].correlation_id.as_deref(), Some("corr-1"));
    let task_await = first.task_await.as_ref().unwrap();
    assert_eq!(task_await.cancel_policy, CancelPolicy::Cascade);
    assert_eq!(
        task_await.child.trace_id.as_ref().map(|id| id.as_str()),
        Some("trace-1")
    );
    assert_eq!(task_await.child.correlation_id.as_deref(), Some("corr-1"));
}

#[test]
fn task_await_runner_adapter_emits_explicit_cancel_policy_descriptor() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let descriptor = async_descriptor();
    let mut adapter = TaskAwaitRunnerAdapter::new(
        descriptor,
        client,
        Box::new(|ctx, task| {
            Box::pin(async move {
                ctx.call_with_cancel_policy::<ChildWork>(
                    json!({"from": task.task_id}),
                    CancelPolicy::Detach,
                )
                .await?;
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    );

    let first = adapter
        .run_one_for_test(
            RunnerContext::new(1, 1, "executor:test", Some("lease:test"), "invocation:test"),
            Task::new("parent-1", "parent.work", json!({})),
        )
        .unwrap();

    let task_await = first.task_await.as_ref().unwrap();
    assert_eq!(task_await.cancel_policy, CancelPolicy::Detach);
    assert_eq!(task_await.child.cancel_policy, CancelPolicy::Detach);
}

#[test]
fn task_await_runner_adapter_rejects_self_call_when_policy_disallows_it() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let descriptor = async_descriptor();
    let mut adapter = TaskAwaitRunnerAdapter::new(
        descriptor,
        client,
        Box::new(|ctx, task| {
            Box::pin(async move {
                let task_id = task.task_id.clone();
                ctx.call_targeted::<ParentWork>(
                    "binding:self",
                    "async.runner",
                    json!({"from": task_id}),
                )
                .await?;
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    )
    .with_self_call_policy(false);

    let error = adapter
        .run_one_for_test(
            RunnerContext::new(1, 1, "executor:test", Some("lease:test"), "invocation:test"),
            Task::new("parent-1", "parent.work", json!({})),
        )
        .unwrap_err();

    assert_eq!(error.error().code, "task.self_call_blocked");
}

#[test]
fn task_await_runner_adapter_rejects_external_future_without_wake_source() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let mut adapter = TaskAwaitRunnerAdapter::new(
        async_descriptor(),
        client,
        Box::new(|_ctx, task| {
            Box::pin(async move {
                std::future::pending::<()>().await;
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    );

    let error = adapter
        .run_one_for_test(
            RunnerContext::new(1, 1, "executor:test", Some("lease:test"), "invocation:test"),
            Task::new("parent-1", "parent.work", json!({})),
        )
        .unwrap_err();

    assert_eq!(
        error.error().code,
        mutsuki_runtime_contracts::ERR_RUNNER_AWAITABLE_UNSUPPORTED
    );
}

#[test]
fn task_await_runner_adapter_rejects_undeclared_outbound_protocol() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let mut descriptor = async_descriptor();
    descriptor
        .contract_surfaces
        .retain(|surface| !surface.as_str().starts_with("requires:task_protocol:"));
    let mut adapter = TaskAwaitRunnerAdapter::new(
        descriptor,
        client,
        Box::new(|ctx, task| {
            Box::pin(async move {
                ctx.call::<ChildWork>(json!({})).await?;
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    );

    let error = adapter
        .run_one_for_test(
            RunnerContext::new(1, 1, "executor:test", Some("lease:test"), "invocation:test"),
            Task::new("parent-1", "parent.work", json!({})),
        )
        .unwrap_err();

    assert_eq!(
        error.error().code,
        mutsuki_runtime_contracts::ERR_REGISTRY_UNAUTHORIZED
    );
    assert_eq!(error.error().source, "runtime.sdk.outbound_surface");
}

#[test]
fn task_await_runner_adapter_emits_targeted_child_task_descriptor() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let descriptor = async_descriptor();
    let mut adapter = TaskAwaitRunnerAdapter::new(
        descriptor,
        client,
        Box::new(|ctx, task| {
            Box::pin(async move {
                ctx.call_targeted::<ChildWork>(
                    "binding:child",
                    "child.runner",
                    json!({"from": task.task_id}),
                )
                .await?;
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    );

    let first = adapter
        .run_one_for_test(
            RunnerContext::new(1, 1, "executor:test", Some("lease:test"), "invocation:test"),
            Task::new("parent-1", "parent.work", json!({})),
        )
        .unwrap();

    assert_eq!(first.status, RunnerStatus::Waiting);
    assert_eq!(
        first.tasks[0]
            .target_binding_id
            .as_ref()
            .map(|id| id.as_str()),
        Some("binding:child")
    );
    assert_eq!(first.tasks[0].runner_hint.as_deref(), Some("child.runner"));
    assert_eq!(
        first
            .task_await
            .as_ref()
            .unwrap()
            .child
            .target_binding_id
            .as_ref()
            .map(|id| id.as_str()),
        Some("binding:child")
    );
}

#[test]
fn plugin_builder_loads_manifest_runners_and_host_services() {
    let descriptor = async_descriptor();
    let plugin = PluginBuilder::new("plugin-a")
        .version("1.2.3")
        .protocol_class("macro.echo", ProtocolClass::Effect)
        .protocol_handler(MacroEchoInput::descriptor(), "macro.echo.runner", "default")
        .resource_type::<MacroTextBuffer>()
        .runner(Box::new(TestRunner {
            descriptor: descriptor.clone(),
        }))
        .host_service(
            "service.echo",
            Arc::new(String::from("ready")),
            "test.host.lifecycle",
        )
        .build();

    assert_eq!(plugin.manifest.plugin_id, "plugin-a");
    assert_eq!(plugin.manifest.version, "1.2.3");
    assert_eq!(
        plugin.manifest.provides.protocol_classes.get("macro.echo"),
        Some(&ProtocolClass::Effect)
    );
    assert_eq!(plugin.manifest.provides.runners, vec![descriptor]);
    assert_eq!(plugin.manifest.provides.host_extensions.len(), 1);
    assert_eq!(plugin.manifest.provides.plugin_backends.len(), 1);
    assert_eq!(
        plugin.manifest.provides.plugin_backends[0].deployment_kind,
        PluginDeploymentKind::Builtin
    );
    assert_eq!(
        plugin.manifest.provides.protocols[0].protocol_id,
        "macro.echo"
    );
    assert_eq!(
        plugin.manifest.provides.resource_types[0].kind_id,
        "macro.text_buffer"
    );
    assert_eq!(
        plugin.manifest.provides.handler_bindings[0]
            .target_runner_hint
            .as_deref(),
        Some("macro.echo.runner")
    );
    assert_eq!(plugin.runners.len(), 1);
    assert_eq!(plugin.host_services[0].service_id, "service.echo");

    let mut loader =
        BuiltinPluginLoader::new().with_plugin(Box::new(PluginBuilder::new("plugin-b")));
    let loaded = loader.load_plugins().unwrap();
    assert_eq!(loaded[0].manifest.plugin_id, "plugin-b");
}

#[test]
fn descriptor_builders_create_sdk_authoring_surfaces() {
    let protocol = ProtocolDescriptorBuilder::new("builder.protocol")
        .version("2.0.0")
        .input_schema(json!({"type": "object"}))
        .build();
    let runner = RunnerDescriptorBuilder::new("builder.runner", "builder.plugin")
        .accepts::<MacroEchoInput>()
        .purity(RunnerPurity::Pure)
        .execution_class(ExecutionClass::Cpu)
        .batch_capability(RunnerBatchCapability {
            preferred_batch_size: 32,
            max_batch_entries: 128,
            ..Default::default()
        })
        .payload_capability(RunnerPayloadCapability {
            layouts: vec![PayloadLayout::Row, PayloadLayout::BinaryPacked],
            preferred_layout: PayloadLayout::BinaryPacked,
            zero_copy: true,
        })
        .build();
    let binding = HandlerBindingBuilder::from_protocols::<MacroEchoInput, MacroEchoInput>(
        "binding:builder",
        "builder.plugin",
    )
    .target_runner_hint("builder.runner")
    .pool_id("cpu")
    .priority(7)
    .build();
    let resource =
        ResourceTypeDescriptorBuilder::new("builder.resource", ResourceSemantic::CowVersionedState)
            .schema("builder.resource.v1")
            .provider_id("builder.provider")
            .operations(["collect", "patch"])
            .build();

    assert_eq!(protocol.version, "2.0.0");
    assert_eq!(
        runner.accepted_protocol_ids,
        vec![ProtocolId::from("macro.echo")]
    );
    assert_eq!(
        runner.contract_surfaces,
        vec![SurfaceId::from("runner:builder.runner")]
    );
    assert_eq!(runner.batch.preferred_batch_size, 32);
    assert_eq!(runner.batch.max_batch_entries, 128);
    assert_eq!(runner.payload.preferred_layout, PayloadLayout::BinaryPacked);
    assert_eq!(binding.pool_id, "cpu");
    assert_eq!(binding.priority, 7);
    assert_eq!(resource.provider_id, "builder.provider");
    assert_eq!(
        resource.compatibility.required_operations,
        vec!["collect".to_string(), "patch".to_string()]
    );
}

#[test]
fn batch_helpers_build_submit_and_payload_protocol_shapes() {
    let mut first = Task::new("batch-task-1", "macro.echo", json!({"n": 1}));
    first.resource_requirements = vec![TaskOptions::read("resource:shared", Some(7))];
    first.ordering = TaskOptions::strict_sequence("seq:macro");
    let second = Task::new("batch-task-2", "macro.echo", json!({"n": 2}));

    let batch = TaskBatchBuilder::new("batch:sdk")
        .tick_id("tick:42")
        .task(first.clone())
        .task(second.clone())
        .build();

    assert_eq!(batch.batch_id, "batch:sdk");
    assert_eq!(
        batch.tick_id.as_ref().map(|id| id.as_str()),
        Some("tick:42")
    );
    assert_eq!(batch.tasks.len(), 2);
    assert_eq!(
        batch.tasks[0].resource_requirements[0],
        ResourceRequirement {
            ref_id: "resource:shared".into(),
            mode: ResourceAccessMode::Read,
            expected_version: Some(7),
        }
    );

    let row = BatchPayloadBuilder::row_tasks(&[first, second]);
    assert_eq!(row.layout(), PayloadLayout::Row);
    assert_eq!(row.row_count(), 2);
    let columnar = BatchPayloadBuilder::columnar(
        vec![ColumnPayload {
            name: "n".into(),
            values: vec![json!(1), json!(2)],
        }],
        2,
    );
    assert_eq!(columnar.layout(), PayloadLayout::Columnar);
    assert_eq!(columnar.row_count(), 2);
    let packed = BatchPayloadBuilder::binary_packed("u32-le", vec![1, 0, 0, 0], 1);
    assert!(matches!(
        packed,
        BatchPayload::BinaryPacked(buffer)
            if buffer.encoding == "u32-le" && buffer.row_count == 1
    ));
    let resource = BatchPayloadBuilder::resource_backed(vec![ResourceSlice {
        resource: sdk_resource_ref("resource:payload"),
        offset: 0,
        length: Some(4),
    }]);
    assert_eq!(resource.layout(), PayloadLayout::ResourceBacked);
    assert_eq!(resource.row_count(), 1);
}

#[test]
fn derive_macros_generate_protocol_resource_and_runner_descriptors() {
    let protocol = MacroEchoInput::descriptor();
    let resource = MacroTextBuffer::descriptor();
    let runner = macro_echo_descriptor();

    assert_eq!(protocol.protocol_id, "macro.echo");
    assert_eq!(protocol.version, "1.0.0");
    assert_eq!(resource.kind_id, "macro.text_buffer");
    assert_eq!(resource.semantic, ResourceSemantic::CowVersionedState);
    assert_eq!(resource.operations, vec!["collect", "patch"]);
    assert_eq!(runner.runner_id, "macro.echo.runner");
    assert_eq!(runner.plugin_id, "macro.plugin");
    assert_eq!(
        runner.accepted_protocol_ids,
        vec![ProtocolId::from("macro.echo")]
    );
}

#[test]
fn macro_generated_runner_adapter_suspends_with_child_task_and_await() {
    let client = Arc::new(ManualClient {
        outcomes: Mutex::new(HashMap::new()),
    });
    let mut adapter = macro_echo_adapter(client);

    let first = adapter
        .run_one_for_test(
            RunnerContext::new(1, 1, "executor:test", Some("lease:test"), "invocation:test"),
            Task::new("macro-parent", "macro.echo", json!({})),
        )
        .unwrap();

    assert_eq!(first.status, RunnerStatus::Waiting);
    assert_eq!(first.tasks[0].task_id, "macro-parent:call:1");
    assert_eq!(first.tasks[0].protocol_id, "macro.echo");
    let task_await = first.task_await.as_ref().unwrap();
    assert_eq!(task_await.parent_task_id, "macro-parent");
    assert_eq!(task_await.child.task_id, "macro-parent:call:1");
}

#[test]
fn host_service_registry_freezes_and_rejects_invalid_access() {
    let registry = HostServiceRegistry::new();
    registry
        .register("service.echo", Arc::new(String::from("ready")))
        .unwrap();
    assert_eq!(
        registry.require::<String>("service.echo").unwrap().as_str(),
        "ready"
    );
    assert!(registry.register("service.echo", Arc::new(1usize)).is_err());
    assert!(registry.require::<usize>("service.echo").is_err());
    assert!(registry.require::<String>("service.missing").is_err());

    registry.freeze();
    assert!(registry.is_frozen());
    assert!(registry.register("service.late", Arc::new(1usize)).is_err());
}

#[test]
fn plugin_builder_preserves_rebindable_host_service_contract() {
    let plugin = PluginBuilder::new("service-provider")
        .rebindable_host_service(
            "service.echo",
            Arc::new(String::from("ready")),
            "service.echo.capability",
        )
        .build();

    assert_eq!(plugin.host_services.len(), 1);
    assert!(plugin.host_services[0].rebindable);
}

#[test]
fn static_capability_broker_serves_only_active_load_plan_surfaces() {
    let plan = capability_plan();
    let broker = StaticCapabilityBroker::from_load_plan(&plan);

    assert!(
        broker
            .require_capability("host_extension:host.extension.builtin")
            .is_ok()
    );
    assert_eq!(
        broker
            .require_host_extension("host.extension.builtin")
            .unwrap()
            .extension_id,
        "host.extension.builtin"
    );
    assert_eq!(
        broker
            .require_plugin_backend("plugin.backend.builtin")
            .unwrap()
            .backend_id,
        "plugin.backend.builtin"
    );
    assert_eq!(
        broker
            .require_codec("mutsuki.codec.typed-msgpack.v1")
            .unwrap()
            .codec_id,
        "mutsuki.codec.typed-msgpack.v1"
    );
    assert_eq!(
        broker
            .require_bridge("bridge.abi.binary")
            .unwrap()
            .bridge_id,
        "bridge.abi.binary"
    );
    assert_eq!(
        broker
            .require_scheduler_policy("scheduler.fair")
            .unwrap()
            .policy_id,
        "scheduler.fair"
    );
    assert_eq!(
        broker
            .require_workflow("workflow.linear")
            .unwrap()
            .workflow_id,
        "workflow.linear"
    );
    assert!(
        broker
            .require_plugin_backend("plugin.backend.pruned")
            .is_err()
    );
}

#[test]
fn config_and_event_bridge_do_not_invent_missing_values_or_subscriptions() {
    let config = StaticConfigProvider::new(BTreeMap::from([(
        ("plugin-a".into(), "limit".into()),
        json!(3),
    )]));
    assert_eq!(
        config.get_config("plugin-a", "limit").unwrap(),
        Some(json!(3))
    );
    assert_eq!(config.get_config("plugin-a", "missing").unwrap(), None);

    let bridge = RecordingEventBridge::default();
    bridge
        .publish_runtime_event(RuntimeEvent {
            sequence: 1,
            kind: RuntimeEventKind::Host,
            name: "host.ready".into(),
            subject_id: Some("host".into()),
            attributes: BTreeMap::new(),
            error: None,
        })
        .unwrap();
    bridge
        .publish_domain_event(DomainEvent {
            event_id: "domain-1".into(),
            kind: "test.domain".into(),
            payload: json!({"ok": true}),
        })
        .unwrap();
    bridge.flush().unwrap();

    assert_eq!(bridge.runtime_events().len(), 1);
    assert_eq!(bridge.domain_events().len(), 1);
    assert_eq!(bridge.flush_count(), 1);
}

#[test]
fn task_submitter_adapter_preserves_task_handle_and_outcome_contract() {
    let submitter = Arc::new(ManualSubmitter {
        outcomes: Mutex::new(HashMap::from([(
            "task-1".into(),
            TaskOutcome::Completed {
                task_id: "task-1".into(),
                output: None,
                output_ref: Some("value:1".into()),
            },
        )])),
        cancelled: Mutex::new(Vec::new()),
    });
    let client = TaskSubmitterRuntimeClient::new(submitter.clone());
    let handle = client
        .submit_task(Task::new("task-1", "raw.input", json!({})))
        .unwrap();

    assert_eq!(handle.task_id, "task-1");
    assert!(matches!(
        client.task_outcome(&handle).unwrap(),
        Some(TaskOutcome::Completed { output_ref, .. }) if output_ref.as_ref().map(|id| id.as_str()) == Some("value:1")
    ));
    submitter.cancel_task(&handle).unwrap();
    assert_eq!(
        *submitter.cancelled.lock().expect("cancel mutex poisoned"),
        vec![TaskId::from("task-1")]
    );
}

struct TestRunner {
    descriptor: RunnerDescriptor,
}

impl Runner for TestRunner {
    fn descriptor(&self) -> &RunnerDescriptor {
        &self.descriptor
    }

    fn run_batch(
        &mut self,
        _ctx: RunnerContext,
        batch: WorkBatch,
    ) -> RuntimeResult<CompletionBatch> {
        let results = batch
            .entries
            .iter()
            .map(|entry| EntryCompletion {
                entry_id: entry.entry_id.clone(),
                task_id: entry.task_id.clone(),
                result: Some(RunnerResult::completed(entry.task_id.clone())),
                error: None,
            })
            .collect();
        Ok(CompletionBatch::from_results(&batch, results))
    }
}

struct ManualSubmitter {
    outcomes: Mutex<HashMap<TaskId, TaskOutcome>>,
    cancelled: Mutex<Vec<TaskId>>,
}

impl TaskSubmitter for ManualSubmitter {
    fn submit_batch(&self, batch: TaskBatch) -> RuntimeResult<Vec<TaskHandle>> {
        Ok(batch
            .tasks
            .into_iter()
            .map(|task| TaskHandle {
                task_id: task.task_id,
                protocol_id: task.protocol_id,
                target_binding_id: task.target_binding_id,
                cancel_policy: CancelPolicy::Cascade,
                trace_id: task.trace_id,
                correlation_id: task.correlation_id,
            })
            .collect())
    }

    fn cancel_task(&self, handle: &TaskHandle) -> RuntimeResult<()> {
        self.cancelled
            .lock()
            .expect("cancel mutex poisoned")
            .push(handle.task_id.clone());
        Ok(())
    }

    fn task_outcome(&self, handle: &TaskHandle) -> RuntimeResult<Option<TaskOutcome>> {
        Ok(self
            .outcomes
            .lock()
            .expect("outcome mutex poisoned")
            .get(&handle.task_id)
            .cloned())
    }
}

fn capability_plan() -> RuntimeLoadPlan {
    let host_extension = HostExtensionDescriptor {
        extension_id: "host.extension.builtin".into(),
        kind: HostExtensionKind::PluginBackend,
        supported_deployments: vec![PluginDeploymentKind::Builtin],
        reload_policy: "static".into(),
        drain_required: false,
    };
    let plugin_backend = PluginBackendDescriptor {
        backend_id: "plugin.backend.builtin".into(),
        deployment_kind: PluginDeploymentKind::Builtin,
        task_client_protocol: "mutsuki.task.v1".into(),
        resource_client_protocol: "mutsuki.resource-plan.v1".into(),
        codec_id: Some("mutsuki.codec.typed-msgpack.v1".into()),
        bridge_id: Some("bridge.abi.binary".into()),
    };
    let codec = CodecDescriptor {
        codec_id: "mutsuki.codec.typed-msgpack.v1".into(),
        media_type: "application/vnd.mutsuki.msgpack".into(),
        version: "1.0.0".into(),
        connection_scoped: true,
    };
    let bridge = BridgeDescriptor {
        bridge_id: "bridge.abi.binary".into(),
        deployment_kind: PluginDeploymentKind::Abi,
        codec_ids: vec!["mutsuki.codec.typed-msgpack.v1".into()],
        drain_policy: "connection_drain".into(),
    };
    let scheduler = SchedulerPolicyDescriptor {
        policy_id: "scheduler.fair".into(),
        version: "1.0.0".into(),
        decision_scope: "dispatch_budget".into(),
    };
    let workflow = WorkflowDescriptor {
        workflow_id: "workflow.linear".into(),
        state_resource_kind: "workflow.instance".into(),
        runner_protocol_id: "workflow.linear.run".into(),
        reload_policy: "state_resource_handoff".into(),
    };
    RuntimeLoadPlan {
        lock_version: 1,
        core_api_version: "mutsuki-core-v1".into(),
        profile_id: "test".into(),
        profile_hash: "sha256:test".into(),
        registry_generation: 1,
        plugins: vec![mutsuki_runtime_contracts::PluginManifest {
            plugin_id: "plugin-a".into(),
            version: "0.1.0".into(),
            api_version: "mutsuki-plugin-v1".into(),
            artifact: PluginArtifact {
                artifact_type: ArtifactType::Native,
                path: "native".into(),
                sha256: "sha256:native".into(),
                companion_artifacts: Vec::new(),
            },
            provides: mutsuki_runtime_contracts::PluginProvides {
                host_extensions: vec![host_extension],
                plugin_backends: vec![plugin_backend],
                codecs: vec![codec],
                bridges: vec![bridge],
                scheduler_policies: vec![scheduler],
                workflows: vec![workflow],
                ..mutsuki_runtime_contracts::PluginProvides::default()
            },
            requires: Vec::new(),
            permissions: PermissionGrant {
                effects: Vec::new(),
                resources: Vec::new(),
            },
            lifecycle: LifecyclePolicy {
                reload_policy: "drain_and_swap".into(),
                unload_timeout_ms: 5000,
                supports_cancel: true,
                supports_dispose: true,
                supports_snapshot: false,
            },
            metadata: BTreeMap::new(),
        }],
        load_order: vec!["plugin-a".into()],
        runner_bindings: BTreeMap::new(),
        plugin_deployments: BTreeMap::new(),
        observability: mutsuki_runtime_contracts::ObservabilityProfile::default(),
        capability_graph: RuntimeCapabilityGraph {
            profile_mode: RuntimeProfileMode::LockedBuiltin,
            provided_capabilities: vec![
                "host_extension:host.extension.builtin".into(),
                "plugin_backend:plugin.backend.builtin".into(),
                "plugin_backend:plugin.backend.pruned".into(),
                "codec:mutsuki.codec.typed-msgpack.v1".into(),
                "bridge:bridge.abi.binary".into(),
                "scheduler_policy:scheduler.fair".into(),
                "workflow:workflow.linear".into(),
            ],
            required_capabilities: Vec::new(),
            active_capabilities: vec![
                "host_extension:host.extension.builtin".into(),
                "plugin_backend:plugin.backend.builtin".into(),
                "codec:mutsuki.codec.typed-msgpack.v1".into(),
                "bridge:bridge.abi.binary".into(),
                "scheduler_policy:scheduler.fair".into(),
                "workflow:workflow.linear".into(),
            ],
            active_capability_providers: Vec::new(),
            active_plugin_extensions: Vec::new(),
            active_resource_providers: Vec::new(),
            active_host_extensions: vec!["host.extension.builtin".into()],
            active_plugin_backends: vec!["plugin.backend.builtin".into()],
            active_codecs: vec!["mutsuki.codec.typed-msgpack.v1".into()],
            active_bridges: vec!["bridge.abi.binary".into()],
            active_scheduler_policies: vec!["scheduler.fair".into()],
            active_workflows: vec!["workflow.linear".into()],
            permission_audit: Vec::new(),
        },
        contract_surfaces: vec![ContractSurface {
            surface_id: "host_extension:host.extension.builtin".into(),
            kind: ContractSurfaceKind::HostExtension,
            owner_plugin_id: "plugin-a".into(),
            fingerprint: "sha256:host.extension.builtin".into(),
            deprecated: false,
        }],
    }
}

struct DemoCheckpointCodec;

impl Checkpointable for DemoCheckpointCodec {
    fn checkpoint(
        &mut self,
        task: &mutsuki_runtime_portability::PortableTask,
        sequence: u64,
    ) -> RuntimeResult<mutsuki_runtime_portability::TaskCheckpoint> {
        Ok(mutsuki_runtime_portability::TaskCheckpoint::new(
            mutsuki_runtime_portability::SchemaIdentity::new("demo.checkpoint", "1.0.0"),
            3,
            sequence,
            task.clone(),
            vec![7, 8, 9],
        ))
    }

    fn restore(
        &mut self,
        checkpoint: &mutsuki_runtime_portability::TaskCheckpoint,
    ) -> RuntimeResult<mutsuki_runtime_portability::PortableTask> {
        checkpoint
            .validate_restore(
                &checkpoint.task.task_schema,
                3,
                &checkpoint.task.input_content_id,
            )
            .map_err(RuntimeFailure::new)?;
        Ok(checkpoint.task.clone())
    }
}

#[test]
fn optional_checkpointable_plugin_can_persist_and_restore_a_local_task() {
    let task = mutsuki_runtime_portability::PortableTask::new(
        Task::new("portable-sdk", "demo.portable", json!({"offset": 12})),
        mutsuki_runtime_portability::SchemaIdentity::new("demo.portable", "1.0.0"),
        mutsuki_runtime_portability::ContentId::new(
            "sha256",
            "input-digest",
            13,
            "application/json",
        ),
        mutsuki_runtime_portability::PortabilityCapability {
            mobility: mutsuki_runtime_portability::ExecutionMobility::Checkpointable,
            retry_safety: mutsuki_runtime_portability::RetrySafety::Verifiable,
            task_acceptance: mutsuki_runtime_portability::TaskAcceptanceDurability::Persisted,
            resource_persistence: mutsuki_runtime_portability::ResourcePersistence::Durable,
            recovery: mutsuki_runtime_portability::RecoveryMode::RestoreCheckpoint,
        },
    );
    let mut codec = DemoCheckpointCodec;

    let checkpoint = codec.checkpoint(&task, 4).unwrap();
    let restored = codec.restore(&checkpoint).unwrap().into_local_task();

    assert_eq!(checkpoint.sequence, 4);
    assert_eq!(checkpoint.payload, vec![7, 8, 9]);
    assert_eq!(restored.task_id, "portable-sdk");
    assert_eq!(restored.lease_id, None);
    assert_eq!(restored.registry_generation, 0);
}

mod grouped_batches {
    use super::*;
    use mutsuki_runtime_contracts::{
        BatchEntry, BatchKey, DispatchLane, OrderingRequirement, WorkResourcePlan,
    };
    use std::sync::mpsc;
    use std::time::Duration;

    fn batch(tasks: &[Task], plan: WorkResourcePlan) -> WorkBatch {
        let entries = tasks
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
                ordering: OrderingRequirement::None,
            })
            .collect();
        WorkBatch {
            batch_id: "batch:grouped".into(),
            tick_id: "tick:grouped".into(),
            batch_key: BatchKey::from("runner:grouped"),
            entries,
            payload: BatchPayload::from_tasks(tasks),
            resource_plan: plan,
            task_leases: Vec::new(),
        }
    }

    fn task(name: &str) -> Task {
        Task::new(name, "test.protocol/v1", json!({ "name": name }))
    }

    /// Entries in one serial group are one conversation: they must not overtake
    /// each other however much parallelism the plan allows elsewhere.
    #[test]
    fn a_serial_group_runs_in_order() {
        let tasks = vec![task("first"), task("second"), task("third")];
        let mut plan = WorkResourcePlan::empty();
        plan.serial_groups = vec![vec!["entry-0".into(), "entry-1".into(), "entry-2".into()]];
        plan.parallelism_limit = 1;
        let seen = Arc::new(Mutex::new(Vec::new()));

        let completion = map_work_batch_entries_grouped(&batch(&tasks, plan), 8, |task| {
            seen.lock().unwrap().push(task.task_id.to_string());
            Ok(RunnerResult::completed(task.task_id.clone()))
        })
        .unwrap();

        assert_eq!(completion.results.len(), 3);
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["first".to_string(), "second".into(), "third".into()]
        );
    }

    /// The whole point: independent groups overlap. Each handler refuses to
    /// finish until the other has started, so this completes only if both are in
    /// flight at once -- and reports a timeout rather than hanging if they are not.
    #[test]
    fn independent_groups_run_concurrently() {
        let tasks = vec![task("alpha"), task("beta")];
        let mut plan = WorkResourcePlan::empty();
        plan.serial_groups = vec![vec!["entry-0".into()], vec!["entry-1".into()]];
        plan.parallelism_limit = 2;

        let (alpha_tx, alpha_rx) = mpsc::channel();
        let (beta_tx, beta_rx) = mpsc::channel();
        let alpha_rx = Mutex::new(alpha_rx);
        let beta_rx = Mutex::new(beta_rx);

        let completion = map_work_batch_entries_grouped(&batch(&tasks, plan), 8, |task| {
            let waited = if task.task_id.as_str() == "alpha" {
                alpha_tx.send(()).ok();
                beta_rx.lock().unwrap().recv_timeout(Duration::from_secs(5))
            } else {
                beta_tx.send(()).ok();
                alpha_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
            };
            waited.map_err(|_| {
                RuntimeError::new(
                    "test.not_concurrent",
                    "test",
                    "the other group never started",
                )
            })?;
            Ok(RunnerResult::completed(task.task_id.clone()))
        })
        .unwrap();

        for result in &completion.results {
            assert!(
                result.error.is_none(),
                "both groups must be in flight together: {:?}",
                result.error
            );
        }
    }

    /// These handlers send real messages, so an entry the plan happens to name
    /// twice must not be executed twice.
    #[test]
    fn an_entry_named_by_two_groups_runs_once() {
        let tasks = vec![task("only")];
        let mut plan = WorkResourcePlan::empty();
        plan.serial_groups = vec![vec!["entry-0".into()]];
        plan.parallel_groups = vec![vec!["entry-0".into()]];
        plan.parallelism_limit = 4;
        let runs = Arc::new(Mutex::new(0_usize));

        let completion = map_work_batch_entries_grouped(&batch(&tasks, plan), 8, |task| {
            *runs.lock().unwrap() += 1;
            Ok(RunnerResult::completed(task.task_id.clone()))
        })
        .unwrap();

        assert_eq!(*runs.lock().unwrap(), 1, "the entry ran more than once");
        assert_eq!(completion.results.len(), 1);
        assert!(completion.results[0].error.is_none());
    }

    /// The runner's declared entry concurrency is a real ceiling: a plan that
    /// permits more parallelism than the runner said it supports must not open
    /// more lanes than that, or the runner exceeds its own descriptor.
    #[test]
    fn the_runners_declared_limit_caps_the_plan() {
        let tasks: Vec<Task> = (0..4).map(|i| task(&format!("task-{i}"))).collect();
        let mut plan = WorkResourcePlan::empty();
        plan.serial_groups = (0..4).map(|i| vec![format!("entry-{i}").into()]).collect();
        plan.parallelism_limit = 4;
        let in_flight = Arc::new(Mutex::new(0_usize));
        let peak = Arc::new(Mutex::new(0_usize));

        map_work_batch_entries_grouped(&batch(&tasks, plan), 1, |task| {
            {
                let mut current = in_flight.lock().unwrap();
                *current += 1;
                let mut peak = peak.lock().unwrap();
                *peak = (*peak).max(*current);
            }
            std::thread::sleep(Duration::from_millis(20));
            *in_flight.lock().unwrap() -= 1;
            Ok(RunnerResult::completed(task.task_id.clone()))
        })
        .unwrap();

        assert_eq!(
            *peak.lock().unwrap(),
            1,
            "a runner declaring one entry in flight must not get four"
        );
    }

    /// A plan that permits nothing must behave exactly like the sequential helper.
    #[test]
    fn a_plan_without_parallelism_matches_the_sequential_helper() {
        let tasks = vec![task("one"), task("two")];
        let mut plan = WorkResourcePlan::empty();
        plan.serial_groups = vec![vec!["entry-0".into()], vec!["entry-1".into()]];
        plan.parallelism_limit = 1;
        let seen = Arc::new(Mutex::new(Vec::new()));

        let completion = map_work_batch_entries_grouped(&batch(&tasks, plan), 8, |task| {
            seen.lock().unwrap().push(task.task_id.to_string());
            Ok(RunnerResult::completed(task.task_id.clone()))
        })
        .unwrap();

        assert_eq!(completion.results.len(), 2);
        assert_eq!(*seen.lock().unwrap(), vec!["one".to_string(), "two".into()]);
    }

    /// A panic poisons only its own lane: the other lane's committed result is
    /// kept, and the panicking group's later entries fail instead of running.
    #[test]
    fn a_panicking_lane_fails_only_its_own_entries() {
        let tasks = vec![task("boom"), task("after-boom"), task("steady")];
        let mut plan = WorkResourcePlan::empty();
        plan.serial_groups = vec![
            vec!["entry-0".into(), "entry-1".into()],
            vec!["entry-2".into()],
        ];
        plan.parallelism_limit = 2;
        let ran = Arc::new(Mutex::new(Vec::new()));

        let completion = map_work_batch_entries_grouped(&batch(&tasks, plan), 8, |task| {
            ran.lock().unwrap().push(task.task_id.to_string());
            assert_ne!(task.task_id.as_str(), "boom", "handler panic under test");
            Ok(RunnerResult::completed(task.task_id.clone()))
        })
        .unwrap();

        let by_task = completion
            .results
            .iter()
            .map(|result| {
                (
                    result.task_id.to_string(),
                    result.error.as_ref().map(|e| e.code.clone()),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(by_task["steady"], None);
        assert_eq!(
            by_task["boom"].as_deref(),
            Some(mutsuki_runtime_contracts::ERR_RUNTIME_HOST_FAILED)
        );
        assert_eq!(
            by_task["after-boom"].as_deref(),
            Some(mutsuki_runtime_contracts::ERR_RUNTIME_HOST_FAILED)
        );
        assert!(!ran.lock().unwrap().contains(&"after-boom".to_string()));
    }
}
