use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use mutsuki_runtime_contracts::{
    CancelPolicy, ERR_TASK_NOT_FOUND, ExecutorId, RunnerDescriptor, RunnerId, RuntimeError,
    SurfaceOccupancy, Task, TaskAwait, TaskId, TaskLease, TaskStatus,
};
use serde_json::Value;

use crate::DispatchBudget;
use crate::RuntimeResult;

mod awaits;
mod claiming;
mod indexes;
mod occupancy;
mod transitions;

use indexes::{ReadySelector, TaskIndexes};

pub const TASK_LEASE_TTL_STEPS: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskHistoryRetention {
    pub max_terminal_records: usize,
    pub max_evicted_task_ids: usize,
}

impl TaskHistoryRetention {
    pub const fn new(max_terminal_records: usize, max_evicted_task_ids: usize) -> Self {
        Self {
            max_terminal_records,
            max_evicted_task_ids,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskRecord {
    pub task: Arc<Task>,
    pub output: Option<Value>,
    pub status: TaskStatus,
    pub claimed_by: Option<RunnerId>,
    pub owner_runner: Option<RunnerId>,
    pub lease: Option<TaskLease>,
    pub failure: Option<RuntimeError>,
    pub attempt_generation: u64,
    pub ready_since_step: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskPoolStatistics {
    pub state_revision: u64,
    pub ready: usize,
    pub running: usize,
    pub waiting: usize,
    pub blocked: usize,
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub expired: usize,
    pub dead_letter: usize,
    pub submitted_total: u64,
    pub attempts_started: u64,
    pub cumulative_queue_steps: u64,
    pub cumulative_execution_steps: u64,
    pub stale_results_rejected: u64,
    pub terminal_records_evicted: u64,
}

impl TaskPoolStatistics {
    pub(super) fn record_status_transition(
        &mut self,
        from: Option<&TaskStatus>,
        to: Option<&TaskStatus>,
    ) {
        if from != to {
            self.state_revision = self.state_revision.saturating_add(1);
        }
        if let Some(from) = from.filter(|status| **status != TaskStatus::Created) {
            let counter = self.status_counter_mut(from);
            *counter = counter.saturating_sub(1);
        }
        if let Some(to) = to.filter(|status| **status != TaskStatus::Created) {
            let counter = self.status_counter_mut(to);
            *counter = counter.saturating_add(1);
        }
    }

    fn status_counter_mut(&mut self, status: &TaskStatus) -> &mut usize {
        match status {
            TaskStatus::Created => unreachable!("created tasks are not stored in TaskPool"),
            TaskStatus::Ready => &mut self.ready,
            TaskStatus::Running => &mut self.running,
            TaskStatus::Waiting => &mut self.waiting,
            TaskStatus::Blocked => &mut self.blocked,
            TaskStatus::Completed => &mut self.completed,
            TaskStatus::Failed => &mut self.failed,
            TaskStatus::Cancelled => &mut self.cancelled,
            TaskStatus::Expired => &mut self.expired,
            TaskStatus::DeadLetter => &mut self.dead_letter,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunnerLoad {
    pub running_count: usize,
    pub waiting_count: usize,
    pub queued_count: usize,
    pub queued_by_lane: BTreeMap<mutsuki_runtime_contracts::DispatchLane, usize>,
    pub pending_weight: usize,
}

#[derive(Clone, Debug, Default)]
pub struct TaskPool {
    tasks: HashMap<TaskId, TaskRecord>,
    pending_cancellations: HashMap<TaskId, PendingCancellation>,
    waits_by_child: HashMap<TaskId, Vec<TaskAwait>>,
    waits_by_parent: HashMap<TaskId, Vec<TaskAwait>>,
    /// Children whose outcome an unfinished parent may still read, and per child how many such
    /// parents there are.
    retained_by_parent: HashMap<TaskId, BTreeMap<TaskId, CancelPolicy>>,
    retaining_parents: HashMap<TaskId, usize>,
    indexes: TaskIndexes,
    ready_selector_cache: RefCell<HashMap<RunnerId, [ReadySelector; 4]>>,
    payload_wire_bytes: HashMap<TaskId, usize>,
    /// Terminal records no parent retains, oldest first and each once.
    terminal_order: VecDeque<TaskId>,
    evicted_task_ids: HashSet<TaskId>,
    evicted_task_order: VecDeque<TaskId>,
    history_retention: Option<TaskHistoryRetention>,
    next_sequence: u64,
    statistics: TaskPoolStatistics,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingCancellation {
    pub failure: Option<RuntimeError>,
}

const READY_SELECTOR_CACHE_CAPACITY: usize = 1024;

impl TaskPool {
    pub fn enqueue(&mut self, task: Task) -> RuntimeResult<TaskId> {
        self.enqueue_at(task, 0)
    }

    pub fn enqueue_at(&mut self, mut task: Task, current_step: u64) -> RuntimeResult<TaskId> {
        let task_id = task.task_id.clone();
        if self.contains_task_id(&task_id) {
            return Err(crate::runtime_failure(
                mutsuki_runtime_contracts::ERR_TASK_DUPLICATE,
                "runtime.task_pool",
                format!("task.enqueue.{task_id}"),
            ));
        }
        let payload_wire_bytes = task.payload.try_wire_len().map_err(|error| {
            crate::runtime_failure(
                mutsuki_runtime_contracts::ERR_RUNTIME_HOST_FAILED,
                "runtime.task_pool",
                format!("task.payload.encode.{task_id}:{error}"),
            )
        })?;
        self.next_sequence += 1;
        if task.created_sequence == 0 {
            task.created_sequence = self.next_sequence;
        }
        self.tasks.insert(
            task_id.clone(),
            TaskRecord {
                task: Arc::new(task),
                output: None,
                status: TaskStatus::Ready,
                claimed_by: None,
                owner_runner: None,
                lease: None,
                failure: None,
                attempt_generation: 0,
                ready_since_step: current_step,
            },
        );
        self.payload_wire_bytes
            .insert(task_id.clone(), payload_wire_bytes);
        self.insert_record_indexes(&task_id);
        self.statistics.submitted_total = self.statistics.submitted_total.saturating_add(1);
        self.statistics
            .record_status_transition(None, Some(&TaskStatus::Ready));
        Ok(task_id)
    }

    pub fn get(&self, task_id: impl AsRef<str>) -> Option<&TaskRecord> {
        self.tasks.get(task_id.as_ref())
    }

    pub(crate) fn contains_task_id(&self, task_id: impl AsRef<str>) -> bool {
        let task_id = task_id.as_ref();
        self.tasks.contains_key(task_id) || self.evicted_task_ids.contains(task_id)
    }

    pub fn records(&self) -> Vec<&TaskRecord> {
        let mut records: Vec<&TaskRecord> = self.tasks.values().collect();
        records.sort_by_key(|record| record.task.created_sequence);
        records
    }

    pub fn configure_history_retention(&mut self, retention: Option<TaskHistoryRetention>) {
        self.history_retention = retention;
        self.terminal_order.clear();
        if let Some(retention) = retention {
            let mut terminal = self
                .tasks
                .values()
                .filter(|record| {
                    transitions::is_terminal_status(&record.status)
                        && !self.retaining_parents.contains_key(&record.task.task_id)
                })
                .map(|record| (record.task.created_sequence, record.task.task_id.clone()))
                .collect::<Vec<_>>();
            terminal.sort_by_key(|(sequence, _)| *sequence);
            self.terminal_order
                .extend(terminal.into_iter().map(|(_, task_id)| task_id));
            self.trim_evicted_task_ids(retention.max_evicted_task_ids);
            self.evicted_task_ids
                .shrink_to(retention.max_evicted_task_ids);
            self.evicted_task_order
                .shrink_to(retention.max_evicted_task_ids);
            self.compact_terminal_history();
        } else {
            self.evicted_task_ids.clear();
            self.evicted_task_order.clear();
        }
    }

    pub fn retained_terminal_records(&self) -> usize {
        let statistics = &self.statistics;
        statistics.completed
            + statistics.failed
            + statistics.cancelled
            + statistics.expired
            + statistics.dead_letter
    }

    pub fn evicted_task_id_count(&self) -> usize {
        self.evicted_task_ids.len()
    }

    #[cfg(test)]
    pub fn get_mut_for_test(&mut self, task_id: impl AsRef<str>) -> &mut TaskRecord {
        let task_id = task_id.as_ref();
        self.tasks
            .get_mut(task_id)
            .expect("test task record must exist")
    }

    pub fn ready_count(&self) -> usize {
        self.statistics.ready
    }

    pub fn running_count(&self) -> usize {
        self.statistics.running
    }

    pub fn waiting_count(&self) -> usize {
        self.statistics.waiting
    }

    pub fn statistics(&self) -> TaskPoolStatistics {
        self.statistics.clone()
    }

    /// Monotonic revision of committed TaskPool-visible state transitions.
    pub fn revision(&self) -> u64 {
        self.statistics.state_revision
    }

    pub(crate) fn record_stale_result_rejection(&mut self) {
        self.statistics.stale_results_rejected =
            self.statistics.stale_results_rejected.saturating_add(1);
    }

    pub fn running_records(&self) -> Vec<&TaskRecord> {
        let mut records: Vec<&TaskRecord> = self
            .tasks
            .values()
            .filter(|record| record.status == TaskStatus::Running)
            .collect();
        records.sort_by_key(|record| record.task.created_sequence);
        records
    }

    pub fn running_records_for_runner(&self, runner_id: impl AsRef<str>) -> Vec<&TaskRecord> {
        let runner_id = runner_id.as_ref();
        let mut records = self
            .running_task_ids(runner_id)
            .into_iter()
            .flatten()
            .filter_map(|task_id| self.tasks.get(task_id))
            .collect::<Vec<_>>();
        records.sort_by_key(|record| record.task.created_sequence);
        records
    }

    pub fn waiting_records_for_runner(&self, runner_id: impl AsRef<str>) -> Vec<&TaskRecord> {
        let runner_id = runner_id.as_ref();
        let mut records = self
            .waiting_task_ids(runner_id)
            .into_iter()
            .flatten()
            .filter_map(|task_id| self.tasks.get(task_id))
            .collect::<Vec<_>>();
        records.sort_by_key(|record| record.task.created_sequence);
        records
    }

    pub fn runner_load(
        &self,
        runner: &RunnerDescriptor,
        step: u64,
        registry_generation: u64,
    ) -> RunnerLoad {
        occupancy::runner_load(self, runner, step, registry_generation)
    }

    pub fn claim_ready(
        &mut self,
        runner: &RunnerDescriptor,
        step: u64,
        registry_generation: u64,
        limit: usize,
    ) -> Vec<Task> {
        self.claim_ready_for_executor(runner, "executor:inline", step, registry_generation, limit)
            .into_iter()
            .map(|(_, task)| task)
            .collect()
    }

    pub fn claim_ready_for_executor(
        &mut self,
        runner: &RunnerDescriptor,
        executor_id: impl Into<ExecutorId>,
        step: u64,
        registry_generation: u64,
        limit: usize,
    ) -> Vec<(TaskLease, Task)> {
        self.claim_ready_for_executor_with_expiry(
            runner,
            executor_id,
            step,
            registry_generation,
            limit,
            Some(step + TASK_LEASE_TTL_STEPS),
        )
    }

    pub fn claim_ready_for_executor_with_expiry(
        &mut self,
        runner: &RunnerDescriptor,
        executor_id: impl Into<ExecutorId>,
        step: u64,
        registry_generation: u64,
        limit: usize,
        expires_at_step: Option<u64>,
    ) -> Vec<(TaskLease, Task)> {
        self.claim_ready_for_executor_with_budget(
            runner,
            executor_id,
            step,
            registry_generation,
            limit,
            None,
            expires_at_step,
        )
    }

    // Keep the explicit claim facts visible at this internal scheduling boundary.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_ready_for_executor_with_budget(
        &mut self,
        runner: &RunnerDescriptor,
        executor_id: impl Into<ExecutorId>,
        step: u64,
        registry_generation: u64,
        limit: usize,
        budget: Option<&DispatchBudget>,
        expires_at_step: Option<u64>,
    ) -> Vec<(TaskLease, Task)> {
        self.claim_ready_for_executor_shared_with_budget(
            runner,
            executor_id,
            step,
            registry_generation,
            limit,
            budget,
            expires_at_step,
        )
        .into_iter()
        .map(|(lease, task)| (lease, task.as_ref().clone()))
        .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim_ready_for_executor_shared_with_budget(
        &mut self,
        runner: &RunnerDescriptor,
        executor_id: impl Into<ExecutorId>,
        step: u64,
        registry_generation: u64,
        limit: usize,
        budget: Option<&DispatchBudget>,
        expires_at_step: Option<u64>,
    ) -> Vec<(TaskLease, Arc<Task>)> {
        claiming::claim_ready_for_executor_with_budget(
            self,
            runner,
            executor_id,
            step,
            registry_generation,
            limit,
            budget,
            expires_at_step,
        )
    }

    pub fn complete(&mut self, lease: &TaskLease, current_step: u64) -> RuntimeResult<()> {
        self.complete_with_output(lease, current_step, None)
    }

    pub(crate) fn complete_with_output(
        &mut self,
        lease: &TaskLease,
        current_step: u64,
        output: Option<Value>,
    ) -> RuntimeResult<()> {
        transitions::complete(self, lease, current_step, output)
    }

    pub fn fail(
        &mut self,
        lease: &TaskLease,
        current_step: u64,
        failure: RuntimeError,
    ) -> RuntimeResult<()> {
        transitions::fail(self, lease, current_step, failure)
    }

    pub fn wait(
        &mut self,
        lease: &TaskLease,
        current_step: u64,
        ready_at_step: Option<u64>,
    ) -> RuntimeResult<()> {
        transitions::wait(self, lease, current_step, ready_at_step)
    }

    pub(crate) fn defer_leased(
        &mut self,
        lease: &TaskLease,
        current_step: u64,
    ) -> RuntimeResult<()> {
        transitions::defer_leased(self, lease, current_step)
    }

    /// Suspends the leased task until `task_await.child` ends. The child may already have ended;
    /// the caller then has to wake its waiters, as after any terminal transition.
    pub fn wait_on_task(
        &mut self,
        lease: &TaskLease,
        current_step: u64,
        task_await: TaskAwait,
    ) -> RuntimeResult<()> {
        awaits::wait_on_task(self, lease, current_step, task_await)
    }

    pub fn block(&mut self, lease: &TaskLease, current_step: u64) -> RuntimeResult<()> {
        transitions::block(self, lease, current_step)
    }

    pub fn wake(&mut self, task_id: impl AsRef<str>, current_step: u64) -> RuntimeResult<()> {
        transitions::wake(self, task_id, current_step)
    }

    pub fn wake_due_tasks(&mut self, current_step: u64) -> Vec<(TaskId, u64)> {
        transitions::wake_due_tasks(self, current_step)
    }

    /// Ready tasks that `runner` accepts and none of `others` does.
    pub(crate) fn ready_only_for(
        &self,
        runner: &RunnerDescriptor,
        others: &[&RunnerDescriptor],
    ) -> Vec<TaskId> {
        let shared: Vec<_> = others
            .iter()
            .flat_map(|other| self.ready_dispatch_queues(other))
            .collect();
        self.ready_dispatch_queues(runner)
            .into_iter()
            .filter(|queue| !shared.iter().any(|other| std::ptr::eq(*other, *queue)))
            .flatten()
            .map(|key| key.task_id().clone())
            .collect()
    }

    pub fn reject_ready(
        &mut self,
        task_id: impl AsRef<str>,
        failure: RuntimeError,
    ) -> RuntimeResult<()> {
        transitions::reject_ready(self, task_id, failure)
    }

    pub fn cancel_running_invocation(
        &mut self,
        runner_id: impl AsRef<str>,
        invocation_id: impl AsRef<str>,
        current_step: u64,
    ) -> usize {
        transitions::cancel_running_invocation(self, runner_id, invocation_id, current_step)
    }

    pub fn cancel_task(&mut self, lease: &TaskLease, current_step: u64) -> RuntimeResult<()> {
        transitions::cancel_task(self, lease, current_step)
    }

    pub fn cancel_by_core(
        &mut self,
        task_id: impl AsRef<str>,
        current_step: u64,
    ) -> RuntimeResult<()> {
        transitions::terminal_by_core(
            self,
            task_id,
            TaskStatus::Cancelled,
            None,
            "cancel",
            current_step,
        )
    }

    pub(crate) fn request_cancel_by_core(
        &mut self,
        task_id: impl AsRef<str>,
        current_step: u64,
        failure: Option<RuntimeError>,
    ) -> RuntimeResult<bool> {
        transitions::request_cancel_by_core(self, task_id, current_step, failure)
    }

    /// Whether a running task was cancelled and only waits for its runner to return.
    pub fn cancellation_requested(&self, task_id: impl AsRef<str>) -> bool {
        self.pending_cancellations.contains_key(task_id.as_ref())
    }

    pub(crate) fn finalize_requested_cancellation(
        &mut self,
        lease: &TaskLease,
        current_step: u64,
    ) -> RuntimeResult<Option<PendingCancellation>> {
        transitions::finalize_requested_cancellation(self, lease, current_step)
    }

    pub fn expire_by_core(
        &mut self,
        task_id: impl AsRef<str>,
        failure: RuntimeError,
        current_step: u64,
    ) -> RuntimeResult<()> {
        transitions::terminal_by_core(
            self,
            task_id,
            TaskStatus::Expired,
            Some(failure),
            "expire",
            current_step,
        )
    }

    pub fn dead_letter_by_core(
        &mut self,
        task_id: impl AsRef<str>,
        failure: RuntimeError,
        current_step: u64,
    ) -> RuntimeResult<()> {
        transitions::terminal_by_core(
            self,
            task_id,
            TaskStatus::DeadLetter,
            Some(failure),
            "dead_letter",
            current_step,
        )
    }

    pub fn abort_all(&mut self, current_step: u64, failure: RuntimeError) -> Vec<TaskId> {
        transitions::abort_all(self, current_step, failure)
    }

    pub(crate) fn ensure_active_lease(
        &self,
        task_id: impl AsRef<str>,
        lease: &TaskLease,
        current_step: u64,
        action: &str,
    ) -> RuntimeResult<()> {
        transitions::ensure_active_lease(self, task_id, lease, current_step, action)
    }

    pub(crate) fn reclaim_expired_task_leases(&mut self, current_step: u64) -> Vec<TaskLease> {
        transitions::reclaim_expired_task_leases(self, current_step)
    }

    pub(crate) fn surface_ids_for_task(
        &self,
        task: &Task,
        protocol_classes: &std::collections::BTreeMap<
            mutsuki_runtime_contracts::ProtocolId,
            mutsuki_runtime_contracts::ProtocolClass,
        >,
    ) -> Vec<mutsuki_runtime_contracts::SurfaceId> {
        occupancy::surface_ids_for_task(task, protocol_classes)
    }

    pub fn awaits_for_parent(&self, task_id: impl AsRef<str>) -> Vec<TaskAwait> {
        awaits::awaits_for_parent(self, task_id)
    }

    pub fn take_waits_for_child(&mut self, child_task_id: impl AsRef<str>) -> Vec<TaskAwait> {
        awaits::take_waits_for_child(self, child_task_id)
    }

    pub(crate) fn retain_for_parent(
        &mut self,
        parent_task_id: &TaskId,
        children: impl IntoIterator<Item = TaskId>,
        cancel_policy: &CancelPolicy,
    ) {
        awaits::retain_for_parent(self, parent_task_id, children, cancel_policy);
    }

    /// Unfinished children that end with `parent_task_id` when it is cancelled: the awaited one
    /// and all others submitted through its awaits, whether or not a wait link names them now.
    pub(crate) fn cascade_children(&self, parent_task_id: impl AsRef<str>) -> Vec<TaskId> {
        awaits::cascade_children(self, parent_task_id)
    }

    pub fn rebind_ready_generation(&mut self, old_generation: u64, new_generation: u64) -> usize {
        transitions::rebind_ready_generation(self, old_generation, new_generation)
    }

    pub(crate) fn surface_occupancy(
        &self,
        protocol_classes: &std::collections::BTreeMap<
            mutsuki_runtime_contracts::ProtocolId,
            mutsuki_runtime_contracts::ProtocolClass,
        >,
    ) -> Vec<SurfaceOccupancy> {
        occupancy::surface_occupancy(self, protocol_classes)
    }

    fn record(&self, task_id: impl AsRef<str>) -> RuntimeResult<&TaskRecord> {
        let task_id = task_id.as_ref();
        self.tasks.get(task_id).ok_or_else(|| {
            crate::runtime_failure(
                ERR_TASK_NOT_FOUND,
                "runtime.task_pool",
                format!("task.{task_id}"),
            )
        })
    }

    fn payload_wire_bytes(&self, task_id: impl AsRef<str>) -> usize {
        self.payload_wire_bytes
            .get(task_id.as_ref())
            .copied()
            .expect("enqueued task must have a cached payload wire size")
    }

    pub(super) fn record_terminal_task(&mut self, task_id: impl AsRef<str>) {
        self.record_terminal_tasks(&[TaskId::from(task_id.as_ref())]);
    }

    /// Moves tasks that ended together, and the children only they retained, into the terminal
    /// history. A child can be on both sides, so nothing is queued before all are released.
    fn record_terminal_tasks(&mut self, task_ids: &[TaskId]) {
        let mut ended = Vec::new();
        for task_id in task_ids {
            ended.extend(awaits::release_children(self, task_id));
            ended.push(task_id.clone());
        }
        if self.history_retention.is_none() {
            return;
        }
        let mut queued = HashSet::new();
        for task_id in ended {
            let evictable = !self.retaining_parents.contains_key(&task_id)
                && self
                    .tasks
                    .get(&task_id)
                    .is_some_and(|record| transitions::is_terminal_status(&record.status));
            if evictable && queued.insert(task_id.clone()) {
                self.terminal_order.push_back(task_id);
            }
        }
        self.compact_terminal_history();
    }

    fn compact_terminal_history(&mut self) {
        let Some(retention) = self.history_retention else {
            return;
        };
        while self.terminal_order.len() > retention.max_terminal_records {
            let task_id = self
                .terminal_order
                .pop_front()
                .expect("terminal history length checked above");
            let status = self
                .tasks
                .get(&task_id)
                .map(|record| record.status.clone())
                .expect("terminal history referenced a missing task record");
            self.remove_record_indexes(&task_id);
            self.tasks.remove(&task_id);
            self.pending_cancellations.remove(&task_id);
            self.payload_wire_bytes.remove(&task_id);
            self.statistics
                .record_status_transition(Some(&status), None);
            self.statistics.terminal_records_evicted =
                self.statistics.terminal_records_evicted.saturating_add(1);
            self.remember_evicted_task_id(task_id, retention.max_evicted_task_ids);
        }
    }

    fn remember_evicted_task_id(&mut self, task_id: TaskId, capacity: usize) {
        if capacity == 0 {
            return;
        }
        self.evicted_task_ids.insert(task_id.clone());
        self.evicted_task_order.push_back(task_id);
        self.trim_evicted_task_ids(capacity);
    }

    fn trim_evicted_task_ids(&mut self, capacity: usize) {
        while self.evicted_task_order.len() > capacity {
            if let Some(expired) = self.evicted_task_order.pop_front() {
                self.evicted_task_ids.remove(&expired);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn payload_wire_bytes_for_test(&self, task_id: impl AsRef<str>) -> usize {
        self.payload_wire_bytes(task_id)
    }

    fn mutate_record_indexed<R>(
        &mut self,
        task_id: impl AsRef<str>,
        mutate: impl FnOnce(&mut TaskRecord) -> RuntimeResult<R>,
    ) -> RuntimeResult<R> {
        let task_id = task_id.as_ref();
        if !self.tasks.contains_key(task_id) {
            return Err(crate::runtime_failure(
                ERR_TASK_NOT_FOUND,
                "runtime.task_pool",
                format!("task.{task_id}"),
            ));
        }
        self.remove_record_indexes(task_id);
        let result = mutate(
            self.tasks
                .get_mut(task_id)
                .expect("task existence checked before indexed mutation"),
        );
        self.insert_record_indexes(task_id);
        result
    }
}
