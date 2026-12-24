use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use mutsuki_runtime_contracts::{RunnerId, TaskHandle, TaskId, TaskStatus};
use mutsuki_runtime_core::{CoreRuntime, RuntimeResult};

use crate::host::HostRuntimeConfig;
use crate::management::ManagementExecutor;

use super::{RunningBatch, task_status};

/// Invocation and task ids a busy runner has to let go of as soon as it returns.
pub(super) type PendingCancels = BTreeMap<RunnerId, BTreeSet<String>>;

/// Reaches the runners of cancelled tasks, whether they are idle or running a batch.
pub(super) struct CancelDelivery<'a> {
    pub(super) config: &'a HostRuntimeConfig,
    pub(super) management: &'a ManagementExecutor,
    pub(super) running_batches_by_task: &'a mut BTreeMap<TaskId, RunningBatch>,
    pub(super) pending_cancels: &'a mut PendingCancels,
}

impl CancelDelivery<'_> {
    /// Cancels tasks with their children and tells the runner of each.
    pub(super) fn cancel_tasks<'h>(
        &mut self,
        core: &mut CoreRuntime,
        handles: impl IntoIterator<Item = &'h TaskHandle>,
    ) -> RuntimeResult<()> {
        let (targets, result) = cancel_in_core(core, handles);
        self.deliver(core, targets);
        result
    }

    /// Tells the runners of tasks that Core has cancelled to let go of them, and of nothing else.
    ///
    /// A running batch is interrupted as a whole only once nobody waits for any of its entries.
    /// Until then an in-process handle marks the single entry, and any other runner drops the
    /// task when it returns; Core discards the cancelled entry's result in both cases.
    pub(super) fn deliver(&mut self, core: &mut CoreRuntime, targets: BTreeMap<TaskId, RunnerId>) {
        let mut cancelled: BTreeMap<String, Vec<TaskId>> = BTreeMap::new();
        for (task_id, runner_id) in targets {
            if let Some(running) = self.running_batches_by_task.get(&task_id) {
                cancelled
                    .entry(running.invocation_id.clone())
                    .or_default()
                    .push(task_id);
            } else if core
                .cancel_runner_invocation(runner_id.as_str(), task_id.as_str())
                .is_err()
            {
                queue_pending_cancel(runner_id, task_id.as_str(), self.pending_cancels);
            }
        }
        let mut whole = self.entries_of(|invocation_id| cancelled.contains_key(invocation_id));
        whole.retain(|_, entries| !entries.iter().any(|entry| is_wanted(core, entry)));
        for (invocation_id, entries) in cancelled {
            if !whole.contains_key(&invocation_id) {
                for task_id in entries {
                    self.cancel_entry(&task_id);
                }
            }
        }
        self.cancel_invocations(whole);
    }

    /// Interrupts every running invocation as a whole.
    pub(super) fn cancel_all(&mut self) {
        let running = self.entries_of(|_| true);
        self.cancel_invocations(running);
    }

    fn entries_of(&self, is_meant: impl Fn(&str) -> bool) -> BTreeMap<String, Vec<TaskId>> {
        let mut entries: BTreeMap<String, Vec<TaskId>> = BTreeMap::new();
        for (task_id, running) in self.running_batches_by_task.iter() {
            if is_meant(&running.invocation_id) {
                entries
                    .entry(running.invocation_id.clone())
                    .or_default()
                    .push(task_id.clone());
            }
        }
        entries
    }

    fn cancel_entry(&mut self, task_id: &TaskId) {
        let Some(entry) = self.running_batches_by_task.get_mut(task_id) else {
            return;
        };
        entry.cancel_requested_at.get_or_insert_with(Instant::now);
        let is_marked = entry.management.as_ref().is_some_and(|handle| {
            handle.cancels_in_process() && handle.cancel(task_id.as_str()).is_ok()
        });
        entry.release_on_return |= !is_marked;
    }

    pub(super) fn cancel_invocations(&mut self, invocations: BTreeMap<String, Vec<TaskId>>) {
        let now = Instant::now();
        for (invocation_id, entries) in invocations {
            let mut is_news = false;
            for task_id in &entries {
                if let Some(entry) = self.running_batches_by_task.get_mut(task_id)
                    && !entry.is_interrupted
                {
                    entry.is_interrupted = true;
                    if entry.async_handle.is_none() {
                        entry.cancel_requested_at.get_or_insert(now);
                    }
                    is_news = true;
                }
            }
            let target = entries.first().filter(|_| is_news);
            let Some(target) = target.and_then(|id| self.running_batches_by_task.get(id)) else {
                continue;
            };
            if let Some(handle) = &target.async_handle {
                if let Some(executor) = &self.config.async_executor {
                    let _ = executor.cancel(handle);
                }
                continue;
            }
            let is_delivered = target.management.as_ref().is_some_and(|handle| {
                if handle.cancels_in_process() {
                    // Apply the flag on the actor thread so `abort` cannot race a
                    // queued worker that has not registered its invocation yet.
                    handle.cancel(&invocation_id).is_ok()
                } else {
                    self.management
                        .cancel(
                            target.runner_id.to_string(),
                            invocation_id.clone(),
                            handle.clone(),
                        )
                        .is_ok()
                }
            });
            if !is_delivered {
                queue_pending_cancel(
                    target.runner_id.clone(),
                    &invocation_id,
                    self.pending_cancels,
                );
            }
        }
    }
}

/// Cancels tasks with their children. Returns those that Core did cancel with the runner that
/// may hold something for each, and the first failure: one task that cannot be cancelled does
/// not keep the runners of the others from hearing of it.
pub(super) fn cancel_in_core<'h>(
    core: &mut CoreRuntime,
    handles: impl IntoIterator<Item = &'h TaskHandle>,
) -> (BTreeMap<TaskId, RunnerId>, RuntimeResult<()>) {
    let mut targets = BTreeMap::new();
    let mut result = Ok(());
    for handle in handles {
        targets.extend(core.task_cancellation_targets(handle));
        let cancelled = core.cancel_task_handle(handle);
        if result.is_ok() {
            result = cancelled;
        }
    }
    targets.retain(|task_id, _| {
        // The record of a task that ended may be gone from the history already.
        core.tasks().cancellation_requested(task_id)
            || task_status(core, task_id).is_none_or(|status| status == TaskStatus::Cancelled)
    });
    (targets, result)
}

/// Whether somebody still waits for the result of a running entry.
pub(super) fn is_wanted(core: &CoreRuntime, task_id: &TaskId) -> bool {
    task_status(core, task_id) == Some(TaskStatus::Running)
        && !core.tasks().cancellation_requested(task_id)
}

pub(super) fn queue_pending_cancel(
    runner_id: RunnerId,
    invocation_or_task_id: &str,
    pending_cancels: &mut PendingCancels,
) {
    pending_cancels
        .entry(runner_id)
        .or_default()
        .insert(invocation_or_task_id.into());
}

pub(super) fn queue_management_retry(
    runner_id: String,
    invocation_id: String,
    running_batches_by_task: &BTreeMap<TaskId, RunningBatch>,
    pending_cancels: &mut PendingCancels,
) {
    if !running_batches_by_task
        .values()
        .any(|task| task.invocation_id == invocation_id)
    {
        return;
    }
    queue_pending_cancel(RunnerId::from(runner_id), &invocation_id, pending_cancels);
}
