//! Running invocation completion, cancellation deadlines, health supervision, and isolation.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mutsuki_runtime_contracts::{
    AsyncInvocationHandle, BatchId, ExecutionClass, RunnerId, TaskHandle, TaskId, TaskStatus,
};
use mutsuki_runtime_core::{
    CoreRuntime, RunnerCompletion, RunnerIsolation, RunnerLoopReport, RunnerManagementHandle,
    RuntimeResult,
};

use crate::async_executor::AsyncExecutorEvent;
use crate::commands::HostRuntimeReply;
use crate::error::host_failure;
use crate::host::HostRuntimeConfig;
use crate::management::ManagementExecutor;
use crate::resource_router;
use crate::worker::{WorkerPools, WorkerStarted};

use super::cancellation::{
    CancelDelivery, PendingCancels, cancel_in_core, is_wanted, queue_pending_cancel,
};

#[derive(Clone)]
/// Actor bookkeeping for one task entry in an active batch. The task and lease
/// authority remains in `CoreRuntime`.
pub(super) struct RunningBatch {
    pub(super) runner_id: RunnerId,
    pub(super) invocation_id: String,
    pub(super) batch_id: BatchId,
    pub(super) execution_class: ExecutionClass,
    pub(super) handle: TaskHandle,
    pub(super) deadline_tick: Option<u64>,
    pub(super) wall_clock_deadline_at: Option<Instant>,
    pub(super) cancel_requested_at: Option<Instant>,
    pub(super) worker_id: Option<String>,
    pub(super) worker_started_at: Option<Instant>,
    pub(super) isolation: RunnerIsolation,
    pub(super) management: Option<Arc<dyn RunnerManagementHandle>>,
    pub(super) async_handle: Option<AsyncInvocationHandle>,
    /// Cancelled alone in a batch that goes on; its runner still has to let go of it.
    pub(super) release_on_return: bool,
    /// The runner was told to end the whole invocation.
    pub(super) is_interrupted: bool,
}

/// Invocation isolated from new work until its late completion is disposed or
/// its hard-process runner has recovered.
pub(super) struct DrainingInvocation {
    pub(super) runner_id: RunnerId,
    pub(super) recover_after_termination: bool,
}

fn apply_pending_cancels(completion: &mut RunnerCompletion, pending_cancels: &mut PendingCancels) {
    let Some(runner) = completion.runner.as_mut() else {
        return;
    };
    let runner_id = runner.descriptor().runner_id.clone();
    let Some(invocation_ids) = pending_cancels.remove(&runner_id) else {
        return;
    };
    for invocation_id in invocation_ids {
        let _ = runner.cancel(&invocation_id);
    }
}

/// Lets the returning runner drop what it kept for entries cancelled while the rest of their
/// batch went on.
fn release_cancelled_entries(
    completion: &mut RunnerCompletion,
    running_batches_by_task: &BTreeMap<TaskId, RunningBatch>,
) {
    let Some(runner) = completion.runner.as_mut() else {
        return;
    };
    for lease in &completion.task_leases {
        if running_batches_by_task
            .get(&lease.task_id)
            .is_some_and(|entry| entry.batch_id == completion.batch_id && entry.release_on_return)
        {
            let _ = runner.cancel(lease.task_id.as_str());
        }
    }
}

fn remove_pending_cancel(
    pending_cancels: &mut PendingCancels,
    runner_id: &mutsuki_runtime_contracts::RunnerId,
    invocation_id: &str,
) {
    let remove_runner = if let Some(invocation_ids) = pending_cancels.get_mut(runner_id) {
        invocation_ids.remove(invocation_id);
        invocation_ids.is_empty()
    } else {
        false
    };
    if remove_runner {
        pending_cancels.remove(runner_id);
    }
}

/// Applies cancellation/disposal fencing before routing a worker completion
/// back through the authoritative core completion path.
pub(super) fn handle_worker_completion(
    mut completion: RunnerCompletion,
    core: &mut CoreRuntime,
    pending_cancels: &mut PendingCancels,
    running_batches_by_task: &mut BTreeMap<TaskId, RunningBatch>,
    draining_invocations: &mut BTreeMap<String, DrainingInvocation>,
) -> RuntimeResult<RunnerLoopReport> {
    let invocation_id = completion.batch_id.to_string();
    if let Some(draining) = draining_invocations.remove(&invocation_id) {
        remove_pending_cancel(pending_cancels, &draining.runner_id, &invocation_id);
        if draining.recover_after_termination {
            let detail = match completion.runner.as_mut() {
                Some(runner) => match runner.recover_after_hard_termination() {
                    Ok(()) => format!("runner {} was terminated and recovered", draining.runner_id),
                    Err(error) => {
                        completion.runner = None;
                        let _ = core.retire_runner_instance(
                            draining.runner_id.clone(),
                            error.error().clone(),
                        );
                        format!("runner {} was terminated: {error}", draining.runner_id)
                    }
                },
                None => "async handler cannot use hard-process recovery".into(),
            };
            completion.result = Err(host_failure("host.runner.hard_timeout", detail));
            remove_running_batch_entries(&completion, running_batches_by_task);
            return core.complete_runner_dispatch(completion);
        }
        apply_pending_cancels(&mut completion, pending_cancels);
        if let Some(mut runner) = completion.runner.take() {
            let _ = runner.cancel(&invocation_id);
            if let Some(management) = runner.management_handle() {
                let _ = management.dispose();
            } else {
                let _ = runner.dispose();
            }
        }
        remove_running_batch_entries(&completion, running_batches_by_task);
        return core.complete_runner_dispatch(completion);
    }

    apply_pending_cancels(&mut completion, pending_cancels);
    release_cancelled_entries(&mut completion, running_batches_by_task);
    remove_running_batch_entries(&completion, running_batches_by_task);
    core.complete_runner_dispatch(completion)
}

pub(super) fn handle_async_event(
    event: AsyncExecutorEvent,
    core: &mut CoreRuntime,
    pending_cancels: &mut PendingCancels,
    running_batches_by_task: &mut BTreeMap<TaskId, RunningBatch>,
    draining_invocations: &mut BTreeMap<String, DrainingInvocation>,
    offloaded_resource_replies: &mut BTreeMap<
        String,
        std::sync::mpsc::Sender<RuntimeResult<HostRuntimeReply>>,
    >,
) -> RuntimeResult<RunnerLoopReport> {
    let (invocation, result) = match event {
        AsyncExecutorEvent::ResourceCompleted {
            invocation,
            reply,
            result,
        } => {
            // Core state changes only here, on the actor thread, however the
            // plan was executed.
            let provider_id = invocation
                .runner_id
                .as_str()
                .strip_prefix("resource:")
                .unwrap_or("");
            let result = resource_router::apply_resource_outcome(core, provider_id, *result);
            answer_resource_caller(
                &invocation.invocation_id,
                result,
                reply,
                offloaded_resource_replies,
            );
            return Ok(RunnerLoopReport {
                claimed_tasks: 0,
                completed_tasks: 0,
            });
        }
        AsyncExecutorEvent::ResourceTimedOut { invocation, reply } => {
            answer_resource_caller(
                &invocation.invocation_id,
                Err(host_failure(
                    "host.async_resource.timeout",
                    format!(
                        "async resource invocation {} timed out",
                        invocation.invocation_id
                    ),
                )),
                reply,
                offloaded_resource_replies,
            );
            return Ok(RunnerLoopReport {
                claimed_tasks: 0,
                completed_tasks: 0,
            });
        }
        AsyncExecutorEvent::ResourcePanicked { invocation, reply } => {
            answer_resource_caller(
                &invocation.invocation_id,
                Err(host_failure(
                    "host.async_resource.panic",
                    format!(
                        "async resource invocation {} panicked",
                        invocation.invocation_id
                    ),
                )),
                reply,
                offloaded_resource_replies,
            );
            return Ok(RunnerLoopReport {
                claimed_tasks: 0,
                completed_tasks: 0,
            });
        }
        AsyncExecutorEvent::Started(invocation) => {
            let now = Instant::now();
            for task_id in &invocation.task_ids {
                if let Some(task) = running_batches_by_task.get_mut(task_id)
                    && task.invocation_id == invocation.invocation_id
                {
                    task.worker_started_at = Some(now);
                }
            }
            return Ok(RunnerLoopReport {
                claimed_tasks: 0,
                completed_tasks: 0,
            });
        }
        AsyncExecutorEvent::Completed { invocation, result } => (invocation, result),
        AsyncExecutorEvent::TimedOut(invocation) => {
            let failure = host_failure(
                "host.async_executor.timeout",
                format!("async invocation {} timed out", invocation.invocation_id),
            );
            (invocation, Err(failure))
        }
        AsyncExecutorEvent::Panicked(invocation) => {
            let failure = host_failure(
                "host.async_executor.panic",
                format!("async invocation {} panicked", invocation.invocation_id),
            );
            (invocation, Err(failure))
        }
        AsyncExecutorEvent::Cancelled(invocation) => {
            let failure = host_failure(
                "host.async_executor.cancelled",
                format!(
                    "async invocation {} was cancelled",
                    invocation.invocation_id
                ),
            );
            (invocation, Err(failure))
        }
    };
    handle_worker_completion(
        RunnerCompletion {
            runner: None,
            task_leases: invocation.task_leases,
            batch_id: invocation.batch_id,
            expected_entries: invocation.expected_entries,
            result,
        },
        core,
        pending_cancels,
        running_batches_by_task,
        draining_invocations,
    )
}

/// Enforces tick, wall-clock, cancellation-grace, and worker-health deadlines
/// without synthesizing replacement completions.
pub(super) fn supervise_running_invocations(
    core: &mut CoreRuntime,
    config: &HostRuntimeConfig,
    pools: &mut WorkerPools,
    management: &ManagementExecutor,
    pending_cancels: &mut PendingCancels,
    running_batches_by_task: &mut BTreeMap<TaskId, RunningBatch>,
    draining_invocations: &mut BTreeMap<String, DrainingInvocation>,
) {
    let mut delivery = CancelDelivery {
        config,
        management,
        running_batches_by_task,
        pending_cancels,
    };
    cancel_expired_tick_deadlines(core, &mut delivery);
    let now = Instant::now();
    let is_over = |since: Option<Instant>, limit: Option<Duration>| {
        since
            .zip(limit)
            .is_some_and(|(since, limit)| now.duration_since(since) >= limit)
    };
    let mut expired: BTreeMap<String, Overrun> = BTreeMap::new();
    for (task_id, task) in delivery.running_batches_by_task.iter_mut() {
        let has_ignored_cancel = is_over(task.cancel_requested_at, config.cancel_grace_period);
        let overrun = if is_over(task.worker_started_at, config.worker_health_timeout)
            || (task.async_handle.is_none()
                && task
                    .wall_clock_deadline_at
                    .is_some_and(|deadline| now >= deadline))
        {
            Overrun::Invocation
        } else if has_ignored_cancel {
            let has_let_go = task
                .management
                .as_ref()
                .is_some_and(|handle| handle.has_let_go(task_id.as_str()));
            if has_let_go {
                // It is over or will not begin. The others may take their time.
                task.cancel_requested_at = None;
                continue;
            }
            Overrun::CancelledEntry
        } else {
            continue;
        };
        let known = expired.entry(task.invocation_id.clone()).or_insert(overrun);
        *known = (*known).max(overrun);
    }
    for (invocation_id, overrun) in expired {
        isolate_invocation(
            &invocation_id,
            overrun,
            core,
            pools,
            &mut delivery,
            draining_invocations,
        );
    }
}

/// Why an invocation is given up on.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Overrun {
    /// A cancelled entry went on past the grace period and holds up the rest of its batch.
    CancelledEntry,
    /// All of it ran past a deadline.
    Invocation,
}

fn cancel_expired_tick_deadlines(core: &mut CoreRuntime, delivery: &mut CancelDelivery<'_>) {
    let current_step = core.current_step();
    let expired: Vec<_> = delivery
        .running_batches_by_task
        .iter()
        .filter(|(task_id, task)| {
            task.deadline_tick
                .is_some_and(|deadline_tick| current_step >= deadline_tick)
                && is_wanted(core, task_id)
        })
        .map(|(_, task)| task.handle.clone())
        .collect();
    if !expired.is_empty() {
        let _ = delivery.cancel_tasks(core, &expired);
    }
}

/// Gives up on an invocation: its tasks and their children end, and its worker takes no more
/// work.
fn isolate_invocation(
    invocation_id: &str,
    overrun: Overrun,
    core: &mut CoreRuntime,
    pools: &mut WorkerPools,
    delivery: &mut CancelDelivery<'_>,
    draining_invocations: &mut BTreeMap<String, DrainingInvocation>,
) {
    let entries: Vec<_> = delivery
        .running_batches_by_task
        .iter()
        .filter(|(_, task)| task.invocation_id == invocation_id)
        .map(|(task_id, _)| task_id.clone())
        .collect();
    let Some(first_task) = entries
        .first()
        .and_then(|task_id| delivery.running_batches_by_task.get(task_id))
        .cloned()
    else {
        return;
    };
    if !draining_invocations.contains_key(invocation_id) {
        let wanted: Vec<_> = entries
            .iter()
            .filter(|task_id| is_wanted(core, task_id))
            .map(|task_id| delivery.running_batches_by_task[task_id].handle.clone())
            .collect();
        match overrun {
            Overrun::Invocation => {
                let (mut targets, _) = cancel_in_core(core, &wanted);
                targets.retain(|task_id, _| entries.binary_search(task_id).is_err());
                delivery.deliver(core, targets);
            }
            Overrun::CancelledEntry => fail_interrupted_entries(core, &first_task, &wanted),
        }
        if matches!(first_task.isolation, RunnerIsolation::Cooperative) {
            // The runner must not begin what is reported as ended.
            delivery.cancel_invocations(BTreeMap::from([(
                invocation_id.to_string(),
                entries.clone(),
            )]));
        }
    }
    for task_id in &entries {
        if let Some(task) = delivery.running_batches_by_task.get_mut(task_id) {
            // Nothing is left to wait for until the runner returns.
            task.wall_clock_deadline_at = None;
            task.cancel_requested_at = None;
            task.worker_started_at = None;
        }
    }
    if first_task.async_handle.is_some() || draining_invocations.contains_key(invocation_id) {
        return;
    }
    queue_pending_cancel(
        first_task.runner_id.clone(),
        invocation_id,
        delivery.pending_cancels,
    );
    let recover_after_termination = match &first_task.isolation {
        RunnerIsolation::Cooperative => false,
        RunnerIsolation::HardProcess(handle) => handle.terminate().is_ok(),
    };
    if !recover_after_termination {
        let _ = core.retire_runner_instance(
            first_task.runner_id.clone(),
            host_failure(
                "host.runner.isolated",
                format!(
                    "runner {} did not stop in time and is out of service",
                    first_task.runner_id
                ),
            )
            .error()
            .clone(),
        );
    }
    draining_invocations.insert(
        invocation_id.to_string(),
        DrainingInvocation {
            runner_id: first_task.runner_id.clone(),
            recover_after_termination,
        },
    );
    if let Some(worker_id) = &first_task.worker_id
        && let Some(pool) = pools.get(&first_task.execution_class)
    {
        let _ = pool.isolate(worker_id);
    }
}

/// Ends the entries that nobody cancelled when their batch is given up on for one that was.
///
/// They do not go back to the queue: the Host cannot tell which of them had effects already, and
/// a runner without a process of its own does not come back after its worker was isolated.
fn fail_interrupted_entries(core: &mut CoreRuntime, batch: &RunningBatch, entries: &[TaskHandle]) {
    let task_leases: Vec<_> = entries
        .iter()
        .filter_map(|entry| core.tasks().get(&entry.task_id)?.lease.clone())
        .collect();
    if task_leases.is_empty() {
        return;
    }
    let _ = core.complete_runner_dispatch(RunnerCompletion {
        runner: None,
        task_leases,
        batch_id: batch.batch_id.clone(),
        expected_entries: Vec::new(),
        result: Err(host_failure(
            "host.runner.batch_interrupted",
            format!(
                "another task of the batch ignored its cancellation, runner {} was interrupted",
                batch.runner_id
            ),
        )),
    });
}

pub(super) fn task_status(core: &CoreRuntime, task_id: impl AsRef<str>) -> Option<TaskStatus> {
    core.tasks()
        .get(task_id)
        .map(|record| record.status.clone())
}

pub(super) fn mark_worker_started(
    started: WorkerStarted,
    running_batches_by_task: &mut BTreeMap<TaskId, RunningBatch>,
) {
    let now = Instant::now();
    for task_id in &started.task_ids {
        let Some(task) = running_batches_by_task.get_mut(task_id) else {
            continue;
        };
        if task.invocation_id == started.invocation_id
            && task.runner_id == started.runner_id
            && task.batch_id == started.batch_id
            && task.execution_class == started.execution_class
        {
            task.worker_id = Some(started.worker_id.clone());
            task.worker_started_at = Some(now);
        }
    }
}

fn remove_running_batch_entries(
    completion: &RunnerCompletion,
    running_batches_by_task: &mut BTreeMap<TaskId, RunningBatch>,
) {
    for lease in &completion.task_leases {
        running_batches_by_task.remove(&lease.task_id);
    }
}

/// Answers whoever is waiting on a resource invocation. An offloaded command
/// came in on the synchronous mailbox and its caller waits on a parked channel;
/// a natively async one waits on the executor's own oneshot.
fn answer_resource_caller(
    invocation_id: &str,
    result: RuntimeResult<HostRuntimeReply>,
    reply: tokio::sync::oneshot::Sender<RuntimeResult<HostRuntimeReply>>,
    offloaded_resource_replies: &mut BTreeMap<
        String,
        std::sync::mpsc::Sender<RuntimeResult<HostRuntimeReply>>,
    >,
) {
    match offloaded_resource_replies.remove(invocation_id) {
        Some(parked) => {
            let _ = parked.send(result);
        }
        None => {
            let _ = reply.send(result);
        }
    }
}
