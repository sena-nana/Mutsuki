use std::sync::{Arc, Mutex};

use mutsuki_runtime_contracts::*;
use serde_json::json;

use crate::*;

use super::fixtures::*;
#[test]
fn reload_allows_additive_and_blocks_breaking_surfaces() {
    let plan = load_plan(Vec::new(), Vec::new());
    let runners: Vec<Box<dyn Runner>> = runners_with_kernel!();
    let mut runtime = CoreRuntime::boot(plan.clone(), runners).unwrap();

    let mut additive = plan.clone();
    additive.registry_generation = 2;
    additive.contract_surfaces.push(ContractSurface {
        surface_id: "runner:new".into(),
        kind: ContractSurfaceKind::Runner,
        owner_plugin_id: "plugin-a".into(),
        fingerprint: "sha256:new".into(),
        deprecated: false,
    });
    let decision = runtime.reload_load_plan_only(additive).unwrap();
    assert!(
        decision
            .changes
            .iter()
            .any(|change| change.compatibility == SurfaceCompatibility::Additive)
    );

    let mut breaking = plan;
    breaking.contract_surfaces[0].fingerprint = "sha256:changed".into();
    let err = runtime.reload_load_plan_only(breaking).unwrap_err();
    assert_eq!(err.error().code, ERR_RELOAD_BLOCKED);
}

#[test]
fn reload_with_runners_swaps_registry_generation_and_rebinds_ready_tasks() {
    let worker_v1 = runner_descriptor("worker", "raw.input", RunnerPurity::Pure);
    let plan_v1 = load_plan(vec![worker_v1.clone()], Vec::new());
    let runners_v1: Vec<Box<dyn Runner>> = runners_with_kernel!(completed_runner!(worker_v1));
    let mut runtime = CoreRuntime::boot(plan_v1, runners_v1).unwrap();
    runtime
        .enqueue_task(Task::new("task-before-reload", "raw.input", json!({})))
        .unwrap();

    let mut worker_v2 = runner_descriptor("worker", "raw.input", RunnerPurity::Pure);
    worker_v2.plugin_generation = 2;
    let mut plan_v2 = load_plan(vec![worker_v2.clone()], Vec::new());
    plan_v2.registry_generation = 2;
    let runners_v2: Vec<Box<dyn Runner>> = runners_with_kernel!(
        2;
        boxed_runner!(worker_v2, |task| {
            let mut result = RunnerResult::completed(task.task_id.clone());
            result.events.push(DomainEvent {
                event_id: "handled-by-v2".into(),
                kind: "runner.v2.handled".into(),
                payload: json!({}),
            });
            result
        })
    );

    runtime.reload_with_runners(plan_v2, runners_v2).unwrap();
    runtime.run_until_idle(4).unwrap();

    assert_eq!(
        runtime
            .tasks()
            .get("task-before-reload")
            .unwrap()
            .task
            .registry_generation,
        2
    );
    assert!(runtime.events().iter().any(|event| {
        event.name == "runner.v2.handled"
            && event.subject_id.as_deref() == Some("task-before-reload")
            && event.attributes.get("domain_event_id")
                == Some(&ScalarValue::String("handled-by-v2".into()))
    }));
}

#[test]
fn reload_cancels_clean_running_invocation_and_retries_on_new_generation() {
    let worker_v1 = runner_descriptor("worker", "sim.work", RunnerPurity::Pure);
    let plan_v1 = load_plan(vec![worker_v1.clone()], Vec::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runners_v1: Vec<Box<dyn Runner>> = vec![
        Box::new(ContinuingRunner::new(worker_v1, calls.clone())),
        kernel_runner!(1),
    ];
    let mut runtime = CoreRuntime::boot(plan_v1, runners_v1).unwrap();
    runtime
        .enqueue_task(Task::new("running-clean", "sim.work", json!({})))
        .unwrap();
    runtime.tick_once().unwrap();

    assert_eq!(
        runtime.running_invocations()[0].pollution,
        InvocationPollution::Clean
    );
    assert_eq!(
        runtime.running_invocations()[0].invocation_id,
        "task-lease-1-running-clean-1"
    );

    let mut worker_v2 = runner_descriptor("worker", "sim.work", RunnerPurity::Pure);
    worker_v2.plugin_generation = 2;
    let mut plan_v2 = load_plan(vec![worker_v2.clone()], Vec::new());
    plan_v2.registry_generation = 2;
    let runners_v2: Vec<Box<dyn Runner>> = runners_with_kernel!(2; completed_runner!(worker_v2));

    runtime.reload_with_runners(plan_v2, runners_v2).unwrap();

    assert_eq!(
        calls.lock().expect("calls mutex poisoned").as_slice(),
        &["cancel:task-lease-1-running-clean-1", "dispose:worker"]
    );
    let record = runtime.tasks().get("running-clean").unwrap();
    assert_eq!(record.status, TaskStatus::Ready);
    assert_eq!(record.task.registry_generation, 2);
    assert_eq!(runtime.draining_generation_count(), 0);

    runtime.tick_once().unwrap();
    assert_eq!(
        runtime.tasks().get("running-clean").unwrap().status,
        TaskStatus::Completed
    );
}

fn execute_dispatch(dispatch: crate::RunnerDispatch) -> crate::RunnerCompletion {
    let crate::RunnerDispatch {
        target,
        ctx,
        task_leases,
        batch,
    } = dispatch;
    let crate::RunnerDispatchTarget::Sync(mut runner) = target else {
        panic!("test expected a synchronous runner dispatch");
    };
    let batch_id = batch.batch_id.clone();
    let expected_entries = batch.entries.clone();
    let result = runner.run_batch(ctx, batch);
    crate::RunnerCompletion {
        runner: Some(runner),
        task_leases,
        batch_id,
        expected_entries,
        result,
    }
}

/// A Host-executed dispatch can outlive the reload that retired its generation. Its completion
/// has to be reconciled against the registry that lent the instance out, not the registry that
/// happens to be active when it lands: routing it to the active registry both mis-resolves the
/// descriptor and parks a retired plugin instance where the next claim can pick it up.
#[test]
fn completion_that_outlives_a_reload_settles_its_own_draining_generation() {
    let effect_v1 = runner_descriptor("effect.chat", "effect.chat.send", RunnerPurity::Effectful);
    let plan_v1 = load_plan(vec![effect_v1.clone()], Vec::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runners_v1: Vec<Box<dyn Runner>> = vec![
        Box::new(CompletingRunner::new(effect_v1, calls.clone())),
        kernel_runner!(1),
    ];
    let mut runtime = CoreRuntime::boot(plan_v1, runners_v1).unwrap();
    runtime
        .enqueue_task(Task::new("in-flight", "effect.chat.send", json!({})))
        .unwrap();
    let (_, mut dispatches) = runtime
        .claim_ready_dispatches(
            |_descriptor, _load, _step, _generation| {
                Ok(ScheduleDecision::new("test", 1, "claim").clamp_to(1))
            },
            None,
        )
        .unwrap();
    let dispatch = dispatches.pop().expect("one in-flight dispatch");
    assert_eq!(dispatch.task_leases[0].registry_generation, 1);

    let mut effect_v2 =
        runner_descriptor("effect.chat", "effect.chat.send", RunnerPurity::Effectful);
    effect_v2.plugin_generation = 2;
    let mut plan_v2 = load_plan(vec![effect_v2.clone()], Vec::new());
    plan_v2.registry_generation = 2;
    let runners_v2: Vec<Box<dyn Runner>> = runners_with_kernel!(2; completed_runner!(effect_v2));
    runtime.reload_with_runners(plan_v2, runners_v2).unwrap();
    assert_eq!(runtime.draining_generation_count(), 1);

    runtime
        .complete_runner_dispatch(execute_dispatch(dispatch))
        .unwrap();
    runtime.settle_draining_generations().unwrap();

    // The generation-1 instance went back to the draining registry, which could then dispose it.
    assert_eq!(runtime.draining_generation_count(), 0);
    assert!(
        calls
            .lock()
            .expect("calls mutex poisoned")
            .iter()
            .any(|call| call == "dispose:effect.chat")
    );

    // The retired instance must not serve anything after it was returned: only the
    // generation-1 dispatch may appear in its call log.
    runtime
        .enqueue_task(Task::new("after-reload", "effect.chat.send", json!({})))
        .unwrap();
    runtime.run_until_idle(4).unwrap();
    assert_eq!(
        runtime.tasks().get("after-reload").unwrap().status,
        TaskStatus::Completed
    );
    let recorded = calls.lock().expect("calls mutex poisoned").clone();
    assert!(!recorded.iter().any(|call| call.ends_with("after-reload")));
}

/// A targeted reload only waits for the plugins it replaces, so a retained plugin may be executing
/// a dispatch while the registry is swapped. Its instance is merely lent out: the reload must
/// neither fail nor retire it, even while a replaced plugin of the same generation is draining.
#[test]
fn targeted_reload_keeps_a_retained_runner_that_is_lent_out() {
    let retained = runner_descriptor("retained", "effect.retained", RunnerPurity::Effectful);
    let replaced = |generation| {
        let mut descriptor =
            runner_descriptor("replaced", "effect.replaced", RunnerPurity::Effectful);
        descriptor.plugin_id = "plugin-b".into();
        descriptor.plugin_generation = generation;
        descriptor
    };
    let plan = |generation| {
        let mut plan = load_plan(vec![retained.clone()], Vec::new());
        let mut other = load_plan(vec![replaced(generation)], Vec::new())
            .plugins
            .into_iter()
            .find(|plugin| plugin.plugin_id == "plugin-a")
            .expect("fixture plugin");
        other.plugin_id = "plugin-b".into();
        plan.plugins.push(other);
        plan.registry_generation = generation;
        plan
    };
    let retained_calls = Arc::new(Mutex::new(Vec::new()));
    let replaced_calls = Arc::new(Mutex::new(Vec::new()));
    let runners: Vec<Box<dyn Runner>> = runners_with_kernel!(
        Box::new(CompletingRunner::new(
            retained.clone(),
            retained_calls.clone()
        )),
        Box::new(CompletingRunner::new(replaced(1), replaced_calls.clone())),
    );
    let mut runtime = CoreRuntime::boot(plan(1), runners).unwrap();
    for (task, protocol) in [
        ("retained-1", "effect.retained"),
        ("replaced-1", "effect.replaced"),
    ] {
        runtime
            .enqueue_task(Task::new(task, protocol, json!({})))
            .unwrap();
    }
    let (_, dispatches) = runtime
        .claim_ready_dispatches(
            |_descriptor, _load, _step, _generation| {
                Ok(ScheduleDecision::new("test", 1, "claim").clamp_to(1))
            },
            None,
        )
        .unwrap();
    assert_eq!(dispatches.len(), 2);

    for generation in 2..=3 {
        runtime
            .reload_targeted_with_async_handlers(
                plan(generation),
                vec![completed_runner!(replaced(generation))],
                Vec::new(),
                ["plugin-b".into()].into(),
            )
            .unwrap();
    }

    for dispatch in dispatches {
        runtime
            .complete_runner_dispatch(execute_dispatch(dispatch))
            .unwrap();
    }
    runtime.settle_draining_generations().unwrap();
    assert_eq!(runtime.draining_generation_count(), 0);
    runtime
        .enqueue_task(Task::new("retained-2", "effect.retained", json!({})))
        .unwrap();
    runtime.run_until_idle(4).unwrap();

    for task in ["retained-1", "replaced-1", "retained-2"] {
        assert_eq!(
            runtime.tasks().get(task).unwrap().status,
            TaskStatus::Completed,
            "{task}"
        );
    }
    let disposed = |calls: &Arc<Mutex<Vec<String>>>| {
        calls
            .lock()
            .expect("calls mutex poisoned")
            .iter()
            .any(|call| call.starts_with("dispose:"))
    };
    assert!(!disposed(&retained_calls));
    assert!(disposed(&replaced_calls));
}

#[test]
fn reload_keeps_polluted_running_invocation_in_draining_generation() {
    let effect_v1 = runner_descriptor("effect.chat", "effect.chat.send", RunnerPurity::Effectful);
    let plan_v1 = load_plan(vec![effect_v1.clone()], Vec::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runners_v1: Vec<Box<dyn Runner>> = vec![
        Box::new(ContinuingRunner::new(effect_v1, calls.clone())),
        kernel_runner!(1),
    ];
    let mut runtime = CoreRuntime::boot(plan_v1, runners_v1).unwrap();
    runtime
        .enqueue_task(Task::new("running-effect", "effect.chat.send", json!({})))
        .unwrap();
    runtime.tick_once().unwrap();

    assert_eq!(
        runtime.running_invocations()[0].pollution,
        InvocationPollution::Polluted
    );

    let mut effect_v2 =
        runner_descriptor("effect.chat", "effect.chat.send", RunnerPurity::Effectful);
    effect_v2.plugin_generation = 2;
    let mut plan_v2 = load_plan(vec![effect_v2.clone()], Vec::new());
    plan_v2.registry_generation = 2;
    let runners_v2: Vec<Box<dyn Runner>> = runners_with_kernel!(2; completed_runner!(effect_v2));

    runtime.reload_with_runners(plan_v2, runners_v2).unwrap();

    assert!(calls.lock().expect("calls mutex poisoned").is_empty());
    assert_eq!(runtime.draining_generation_count(), 1);
    assert_eq!(
        runtime.tasks().get("running-effect").unwrap().status,
        TaskStatus::Running
    );
    assert!(
        runtime.plugin_generation_states().iter().any(|state| {
            state.generation == 1 && state.phase == PluginGenerationPhase::Draining
        })
    );
}

#[test]
fn tasks_fail_only_while_no_instance_of_any_accepting_runner_is_left() {
    let mut worker = runner_descriptor("worker", "raw.input", RunnerPurity::Pure);
    worker.concurrency = RunnerConcurrency::Sharded { instances: 2 };
    worker.batch.max_batch_entries = 1;
    worker.batch.preferred_batch_size = 1;
    worker.batch.max_inflight_batches = 2;
    worker.accepted_protocol_ids.push("shared.input".into());
    let backup = runner_descriptor("backup", "shared.input", RunnerPurity::Pure);
    let descriptors = |generation| {
        [&worker, &backup].map(|descriptor| {
            let mut descriptor = descriptor.clone();
            descriptor.plugin_generation = generation;
            descriptor
        })
    };
    let runners = |generation: u64| -> Vec<Box<dyn Runner>> {
        let [worker, backup] = descriptors(generation);
        runners_with_kernel!(
            generation;
            completed_runner!(worker.clone()),
            completed_runner!(worker),
            completed_runner!(backup)
        )
    };
    let plan = |generation| {
        let mut plan = load_plan(descriptors(generation).to_vec(), Vec::new());
        plan.registry_generation = generation;
        plan
    };
    let mut runtime = CoreRuntime::boot(plan(1), runners(1)).unwrap();
    let submit = |runtime: &mut CoreRuntime, id: &str, protocol: &str| {
        runtime
            .submit_task(Task::new(id, protocol, json!({})))
            .unwrap();
    };
    let ended = |runtime: &mut CoreRuntime, id: &str| {
        runtime.run_until_idle(4).unwrap();
        let record = runtime.tasks().get(id).unwrap();
        let code = record.failure.as_ref().map(|error| error.code.clone());
        (record.status.clone(), code)
    };
    let lose_one = |runtime: &mut CoreRuntime, id: &str| {
        submit(runtime, id, "raw.input");
        let (_, mut dispatches) = runtime
            .claim_ready_dispatches(
                |_, _, _, _| Ok(ScheduleDecision::new("test", 1, "test")),
                None,
            )
            .unwrap();
        assert_eq!(dispatches.len(), 1);
        let failure = RuntimeError::new("test.lost", "test", "worker");
        runtime.retire_runner_instance("worker", failure).unwrap();
        dispatches.remove(0)
    };

    let first = lose_one(&mut runtime, "stuck-1");
    submit(&mut runtime, "second-instance", "raw.input");
    assert_eq!(
        ended(&mut runtime, "second-instance"),
        (TaskStatus::Completed, None)
    );

    let second = lose_one(&mut runtime, "stuck-2");
    submit(&mut runtime, "nobody", "raw.input");
    assert_eq!(
        ended(&mut runtime, "nobody"),
        (TaskStatus::Failed, Some("test.lost".into()))
    );
    submit(&mut runtime, "other-runner", "shared.input");
    assert_eq!(
        ended(&mut runtime, "other-runner"),
        (TaskStatus::Completed, None)
    );

    for dispatch in [first, second] {
        let error = RuntimeError::new("test.stopped", "test", "worker");
        runtime
            .complete_runner_dispatch(RunnerCompletion {
                runner: None,
                task_leases: dispatch.task_leases,
                batch_id: dispatch.batch.batch_id,
                expected_entries: dispatch.batch.entries,
                result: Err(RuntimeFailure::new(error)),
            })
            .unwrap();
    }
    runtime
        .reload_targeted_with_async_handlers(
            plan(2),
            runners(2),
            Vec::new(),
            ["plugin-a".into()].into(),
        )
        .unwrap();
    submit(&mut runtime, "reloaded", "raw.input");
    assert_eq!(
        ended(&mut runtime, "reloaded"),
        (TaskStatus::Completed, None)
    );
}
