use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use mutsuki_runtime_contracts::{
    ContractSurface, ERR_RUNTIME_ABORTED, ERR_RUNTIME_NOT_ACCEPTING, HandlerBinding,
    ObservabilityPage, ObservabilityProfile, PluginId, ProtocolClass, ProtocolId, RefId, RunnerId,
    RuntimeError, RuntimeEvent, RuntimeEventKind, RuntimeLoadPlan, ScalarValue, TaskId, TaskStatus,
    TraceSpan,
};
use serde_json::Value;

use crate::logs::{EventLog, TraceLog};
use crate::registry::{
    HandlerBindingRegistry, PluginGenerationPhase, PluginGenerationState, RegistrySnapshot,
    RunnerRegistry, validate_runtime_descriptors,
};
use crate::runner::{AsyncBatchHandler, Runner};
use crate::state_store::StateStore;
use crate::{
    ResourceManager, RuntimeFailure, RuntimeResult, TaskHistoryRetention, TaskPool,
    TaskPoolStatistics,
};

mod reload;
mod resource_api;
mod runner_loop;
mod scheduler;
mod task_api;

pub use reload::{InvocationPollution, RunningInvocationDisposition};
pub use runner_loop::{RunnerCompletion, RunnerDispatch, RunnerDispatchTarget};
pub use scheduler::{DispatchBudget, LaneBudget, ScheduleDecision};

#[derive(Clone, Debug, PartialEq)]
pub struct TaskResultSnapshot {
    pub task_id: TaskId,
    pub status: mutsuki_runtime_contracts::TaskStatus,
    pub output: Option<Value>,
    pub output_ref: Option<RefId>,
    pub continuation_ref: Option<RefId>,
    pub failure: Option<RuntimeError>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RuntimeStopState {
    #[default]
    Running,
    Draining,
    Aborted,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeStatistics {
    pub tasks: TaskPoolStatistics,
    pub retained_events: usize,
    pub dropped_events: u64,
    pub retained_traces: usize,
    pub dropped_traces: u64,
    pub scheduler_decisions: u64,
}

struct DrainingGeneration {
    registry_generation: u64,
    runner_ids: Vec<RunnerId>,
    plugin_ids: std::collections::BTreeSet<PluginId>,
    registry: RunnerRegistry,
}

pub struct CoreRuntime {
    load_plan: RuntimeLoadPlan,
    handler_bindings: HandlerBindingRegistry,
    surfaces: Vec<ContractSurface>,
    protocol_classes: BTreeMap<ProtocolId, ProtocolClass>,
    registry: RunnerRegistry,
    draining_generations: Vec<DrainingGeneration>,
    generation_states: Vec<PluginGenerationState>,
    tasks: TaskPool,
    resources: ResourceManager,
    states: StateStore,
    events: EventLog,
    traces: TraceLog,
    scheduler_decisions: u64,
    current_step: u64,
    stop_state: RuntimeStopState,
}

impl CoreRuntime {
    pub fn boot(load_plan: RuntimeLoadPlan, runners: Vec<Box<dyn Runner>>) -> RuntimeResult<Self> {
        Self::boot_with_async_handlers(load_plan, runners, Vec::new())
    }

    pub fn boot_with_async_handlers(
        load_plan: RuntimeLoadPlan,
        runners: Vec<Box<dyn Runner>>,
        async_handlers: Vec<Arc<dyn AsyncBatchHandler>>,
    ) -> RuntimeResult<Self> {
        let runner_descriptors: Vec<_> = runners
            .iter()
            .map(|runner| runner.descriptor().clone())
            .chain(
                async_handlers
                    .iter()
                    .map(|handler| handler.descriptor().clone()),
            )
            .collect();
        validate_runtime_descriptors(&load_plan, &runner_descriptors)?;
        let mut registry = RunnerRegistry::default();
        for runner in runners {
            registry.register(runner)?;
        }
        for handler in async_handlers {
            registry.register_async_handler(handler)?;
        }
        registry.validate_instance_counts()?;
        registry.freeze(load_plan.registry_generation);
        let handler_bindings = HandlerBindingRegistry::from_load_plan(&load_plan);
        let generation_states =
            reload::generation_states_for_plan(&load_plan, PluginGenerationPhase::Active);
        let events = EventLog::with_profile(load_plan.observability.events.clone());
        let traces = TraceLog::with_profile(load_plan.observability.traces.clone());
        let protocol_classes = protocol_classes_for_plan(&load_plan);
        let states = StateStore::with_profile(load_plan.observability.state_history.clone());
        Ok(Self {
            surfaces: load_plan.contract_surfaces.clone(),
            protocol_classes,
            load_plan,
            handler_bindings,
            registry,
            draining_generations: Vec::new(),
            generation_states,
            tasks: TaskPool::default(),
            resources: ResourceManager::new(),
            states,
            events,
            traces,
            scheduler_decisions: 0,
            current_step: 0,
            stop_state: RuntimeStopState::Running,
        })
    }

    pub fn registry_snapshot(&self) -> RegistrySnapshot {
        RegistrySnapshot {
            generation: self.load_plan.registry_generation,
            frozen: true,
            runners: self.registry.descriptors(),
            handler_bindings: self.handler_bindings.all().to_vec(),
            surfaces: self.surfaces.clone(),
        }
    }

    pub fn handler_bindings(
        &self,
        protocol_id: impl AsRef<str>,
    ) -> Vec<&mutsuki_runtime_contracts::HandlerBinding> {
        self.handler_bindings.query_protocol(protocol_id)
    }

    pub fn register_handler_binding(&mut self, binding: HandlerBinding) -> RuntimeResult<()> {
        Err(crate::runtime_failure(
            mutsuki_runtime_contracts::ERR_REGISTRY_FROZEN,
            "runtime.handler_binding",
            format!("handler_binding.{}", binding.binding_id),
        ))
    }

    pub fn plugin_generation_states(&self) -> &[PluginGenerationState] {
        &self.generation_states
    }

    /// Index of the draining generation that handed out a dispatch, or `None` when the active
    /// registry did.
    ///
    /// A dispatch can outlive the reload that replaced its runner. Its completion must be
    /// reconciled against the registry it was dispatched from, not whatever is active now: the
    /// active registry may no longer declare that runner at all, and returning the borrowed
    /// instance to it would leak a retired plugin generation into live dispatch. A runner that a
    /// targeted reload retained is still the active registry's, whatever generation its lease has.
    fn draining_owner(&self, runner_id: &str, generation: u64) -> Option<usize> {
        if generation == 0 || self.registry.owns_dispatch(runner_id, generation) {
            return None;
        }
        // Newest first: an older generation of the same runner also predates this dispatch.
        self.draining_generations.iter().rposition(|draining| {
            generation <= draining.registry_generation
                && draining.registry.owns_dispatch(runner_id, generation)
        })
    }

    pub(crate) fn registry_for_dispatch(
        &mut self,
        runner_id: &str,
        generation: u64,
    ) -> &mut RunnerRegistry {
        match self.draining_owner(runner_id, generation) {
            Some(index) => &mut self.draining_generations[index].registry,
            None => &mut self.registry,
        }
    }

    pub(crate) fn descriptors_for_dispatch(
        &self,
        runner_id: &str,
        generation: u64,
    ) -> Arc<[mutsuki_runtime_contracts::RunnerDescriptor]> {
        self.draining_owner(runner_id, generation).map_or_else(
            || self.registry.descriptor_snapshot(),
            |index| {
                self.draining_generations[index]
                    .registry
                    .descriptor_snapshot()
            },
        )
    }

    pub fn current_step(&self) -> u64 {
        self.current_step
    }

    /// Earliest future logical step at which task state may become schedulable without an
    /// external event. Hosts can use this to arm one-shot timers instead of polling Core.
    pub fn next_required_step(&self) -> Option<u64> {
        self.tasks.next_required_step_after(self.current_step)
    }

    pub fn stop_state(&self) -> RuntimeStopState {
        self.stop_state
    }

    pub fn begin_drain(&mut self) -> RuntimeResult<RuntimeStopState> {
        match self.stop_state {
            RuntimeStopState::Running => {
                self.stop_state = RuntimeStopState::Draining;
                self.events.record(
                    RuntimeEventKind::Lifecycle,
                    "runtime.drain_started",
                    None,
                    BTreeMap::new(),
                    None,
                );
                Ok(self.stop_state)
            }
            RuntimeStopState::Draining => Ok(self.stop_state),
            RuntimeStopState::Aborted => Err(crate::runtime_failure(
                ERR_RUNTIME_ABORTED,
                "runtime.lifecycle",
                "runtime.drain.aborted",
            )),
        }
    }

    pub fn abort(&mut self, reason: impl Into<String>) -> RuntimeResult<usize> {
        if self.stop_state == RuntimeStopState::Aborted {
            return Ok(0);
        }
        let reason = reason.into();
        self.stop_state = RuntimeStopState::Aborted;
        let mut failure =
            crate::runtime_error(ERR_RUNTIME_ABORTED, "runtime.lifecycle", "runtime.abort");
        failure
            .evidence
            .insert("reason".into(), ScalarValue::String(reason.clone()));
        let aborted = self.tasks.abort_all(self.current_step, failure.clone());
        for task_id in &aborted {
            if !self.tasks.cancellation_requested(task_id) {
                self.record_task_terminal_event(task_id, "task.cancelled", Some(failure.clone()));
            }
        }
        self.events.record(
            RuntimeEventKind::Lifecycle,
            "runtime.aborted",
            None,
            BTreeMap::from([
                ("reason".into(), ScalarValue::String(reason)),
                (
                    "cancelled_tasks".into(),
                    ScalarValue::Int(aborted.len() as i64),
                ),
            ]),
            Some(failure),
        );
        Ok(aborted.len())
    }

    pub fn is_drained(&self) -> bool {
        let statistics = self.tasks.statistics();
        self.stop_state == RuntimeStopState::Draining
            && statistics.ready == 0
            && statistics.running == 0
            && statistics.waiting == 0
            && statistics.blocked == 0
    }

    pub fn configure_event_capacity(&mut self, capacity: usize) {
        self.load_plan.observability.events.capacity = capacity;
        self.events.set_capacity(capacity);
    }

    pub fn configure_observability(&mut self, profile: ObservabilityProfile) {
        self.states
            .configure(profile.state_history.clone(), self.current_step);
        self.events.configure(profile.events.clone());
        self.traces.configure(profile.traces.clone());
        self.load_plan.observability = profile;
    }

    pub fn configure_task_history_retention(&mut self, retention: Option<TaskHistoryRetention>) {
        self.tasks.configure_history_retention(retention);
    }

    pub fn statistics(&self) -> RuntimeStatistics {
        RuntimeStatistics {
            tasks: self.tasks.statistics(),
            retained_events: self.events.retained(),
            dropped_events: self.events.dropped(),
            retained_traces: self.traces.retained(),
            dropped_traces: self.traces.dropped(),
            scheduler_decisions: self.scheduler_decisions,
        }
    }

    pub(crate) fn ensure_accepting_external_tasks(&self) -> RuntimeResult<()> {
        if self.stop_state == RuntimeStopState::Running {
            return Ok(());
        }
        Err(crate::runtime_failure(
            match self.stop_state {
                RuntimeStopState::Aborted => ERR_RUNTIME_ABORTED,
                RuntimeStopState::Draining => ERR_RUNTIME_NOT_ACCEPTING,
                RuntimeStopState::Running => unreachable!(),
            },
            "runtime.lifecycle",
            "runtime.submit",
        ))
    }

    pub(crate) fn ensure_not_aborted(&self) -> RuntimeResult<()> {
        if self.stop_state != RuntimeStopState::Aborted {
            return Ok(());
        }
        Err(crate::runtime_failure(
            ERR_RUNTIME_ABORTED,
            "runtime.lifecycle",
            "runtime.execute.aborted",
        ))
    }

    #[cfg(test)]
    pub(crate) fn register_runner(&mut self, runner: Box<dyn Runner>) -> RuntimeResult<()> {
        self.registry.register(runner)
    }

    #[cfg(test)]
    pub(crate) fn unregister_runner(&mut self, runner_id: impl AsRef<str>) -> RuntimeResult<()> {
        self.registry.unregister(runner_id)?;
        Ok(())
    }

    pub fn runner_heartbeat(
        &mut self,
        runner_id: impl AsRef<str>,
        executor_id: impl AsRef<str>,
    ) -> RuntimeResult<crate::registry::RunnerHeartbeat> {
        self.registry
            .heartbeat(runner_id, executor_id, self.current_step)
    }

    pub fn runner_capability(
        &mut self,
        runner_id: impl AsRef<str>,
        protocol_ids: Vec<ProtocolId>,
        capacity: usize,
    ) -> RuntimeResult<crate::registry::RunnerCapabilityDeclaration> {
        self.registry
            .declare_capability(runner_id, protocol_ids, capacity)
    }

    /// Delivers cooperative cancellation to a runner currently held by Core.
    pub fn cancel_runner_invocation(
        &mut self,
        runner_id: impl AsRef<str>,
        invocation_or_task_id: &str,
    ) -> RuntimeResult<()> {
        self.registry
            .cancel_runner(runner_id, invocation_or_task_id)
    }

    pub fn state_value(&self, ref_id: impl AsRef<str>) -> Option<&(u64, Value)> {
        self.states.get(ref_id)
    }

    pub fn events(&self) -> &VecDeque<RuntimeEvent> {
        self.events.snapshot()
    }

    pub fn trace_spans(&self) -> &VecDeque<TraceSpan> {
        self.traces.spans()
    }

    pub fn trace_spans_after(&self, sequence: u64, limit: usize) -> ObservabilityPage<TraceSpan> {
        self.traces.page_after(sequence, limit)
    }

    fn is_surface_deprecated(&self, surface_id: impl AsRef<str>) -> bool {
        let surface_id = surface_id.as_ref();
        self.surfaces
            .iter()
            .any(|surface| surface.surface_id == surface_id && surface.deprecated)
    }

    fn ensure_surface_not_deprecated(
        &self,
        surface_id: impl AsRef<str>,
        source: &str,
    ) -> RuntimeResult<()> {
        let surface_id = surface_id.as_ref();
        if self.is_surface_deprecated(surface_id) {
            return Err(crate::runtime_failure(
                mutsuki_runtime_contracts::ERR_RELOAD_BLOCKED,
                source,
                format!("surface.deprecated.{surface_id}"),
            ));
        }
        Ok(())
    }

    fn ensure_resource_surfaces_not_deprecated(
        &self,
        schema: &str,
        provider_id: Option<&str>,
        source: &str,
    ) -> RuntimeResult<()> {
        self.ensure_surface_not_deprecated(schema, source)?;
        self.ensure_surface_not_deprecated(&format!("resource_schema:{schema}"), source)?;
        if let Some(provider_id) = provider_id {
            self.ensure_surface_not_deprecated(provider_id, source)?;
            self.ensure_surface_not_deprecated(
                &format!("resource_provider:{provider_id}"),
                source,
            )?;
        }
        Ok(())
    }

    pub(crate) fn ensure_task_can_suspend(&self, task_id: impl AsRef<str>) -> RuntimeResult<()> {
        let task_id = task_id.as_ref();
        let active_mutable = self.resources.active_mutable_lease_routes_for_task(task_id);
        if !active_mutable.is_empty() {
            let mut error = crate::runtime_error(
                mutsuki_runtime_contracts::ERR_RESOURCE_LEASE_CROSS_AWAIT,
                "runtime.resource_manager",
                format!("task.await.{task_id}"),
            );
            error.evidence.insert(
                "active_mutable_leases".into(),
                ScalarValue::String(active_mutable.join(",")),
            );
            return Err(RuntimeFailure::new(error));
        }
        Ok(())
    }

    pub(crate) fn record_task_terminal_event(
        &mut self,
        task_id: impl AsRef<str>,
        name: &str,
        error: Option<RuntimeError>,
    ) {
        let task_id = task_id.as_ref();
        self.events.record_with(|sequence| RuntimeEvent {
            sequence,
            kind: RuntimeEventKind::Task,
            name: name.into(),
            subject_id: Some(task_id.to_string()),
            attributes: BTreeMap::new(),
            error,
        });
    }

    pub(crate) fn wake_tasks_waiting_on(
        &mut self,
        child_task_id: impl AsRef<str>,
    ) -> RuntimeResult<usize> {
        let child_task_id = child_task_id.as_ref();
        let waits = self.tasks.take_waits_for_child(child_task_id);
        let mut woken = 0;
        for task_await in waits {
            if matches!(
                self.task_status(&task_await.parent_task_id),
                Some(TaskStatus::Waiting | TaskStatus::Blocked)
            ) {
                self.tasks
                    .wake(&task_await.parent_task_id, self.current_step)?;
                self.events.record(
                    RuntimeEventKind::Task,
                    "task.wake",
                    Some(task_await.parent_task_id.to_string()),
                    BTreeMap::from([(
                        "child_task_id".into(),
                        ScalarValue::String(child_task_id.to_string()),
                    )]),
                    None,
                );
                woken += 1;
            }
        }
        Ok(woken)
    }

    pub(crate) fn wake_due_tasks(&mut self) -> usize {
        let due_tasks = self.tasks.wake_due_tasks(self.current_step);
        for (task_id, ready_at_step) in &due_tasks {
            self.events.record(
                RuntimeEventKind::Task,
                "task.wake",
                Some(task_id.to_string()),
                BTreeMap::from([
                    ("reason".into(), ScalarValue::String("ready_at_step".into())),
                    (
                        "ready_at_step".into(),
                        ScalarValue::Int(*ready_at_step as i64),
                    ),
                ]),
                None,
            );
        }
        due_tasks.len()
    }

    /// Takes an instance that a dispatch still holds out of service for good. Once a runner has
    /// none left, the tasks that only it accepts fail with `failure`, now and later, instead of
    /// waiting for ever. A reload that brings the runner anew ends this.
    ///
    /// This is about the active generation: the dispatch must not come from a runner that a reload
    /// has replaced since. The Host ensures it by draining a runner's dispatches before replacing
    /// it. The caller must not return the instance with the completion of that dispatch.
    pub fn retire_runner_instance(
        &mut self,
        runner_id: impl Into<RunnerId>,
        failure: RuntimeError,
    ) -> RuntimeResult<usize> {
        self.registry.retire_instance(runner_id.into(), failure);
        self.reject_tasks_of_retired_runners()
    }

    pub(crate) fn reject_tasks_of_retired_runners(&mut self) -> RuntimeResult<usize> {
        if !self.registry.has_retired_instances() {
            return Ok(0);
        }
        let descriptors = self.registry.descriptor_snapshot();
        let (gone, serving): (Vec<_>, Vec<_>) = descriptors
            .iter()
            .partition(|descriptor| self.registry.retirement(descriptor).is_some());
        let mut rejected = 0;
        loop {
            let tasks: Vec<_> = gone
                .iter()
                .filter_map(|runner| Some((runner, self.registry.retirement(runner)?)))
                .flat_map(|(runner, failure)| {
                    self.tasks
                        .ready_only_for(runner, &serving)
                        .into_iter()
                        .map(move |task_id| (task_id, failure.clone()))
                })
                .collect();
            if tasks.is_empty() {
                return Ok(rejected);
            }
            for (task_id, failure) in tasks {
                // Two retired runners may have accepted the same task.
                if self.tasks.reject_ready(&task_id, failure.clone()).is_ok() {
                    self.record_task_terminal_event(&task_id, "task.failed", Some(failure));
                    self.wake_tasks_waiting_on(&task_id)?;
                    rejected += 1;
                }
            }
        }
    }

    pub(crate) fn reject_stale_ready_tasks(&mut self) -> RuntimeResult<usize> {
        let stale_tasks: Vec<_> = self
            .tasks
            .stale_expectation_task_ids()
            .into_iter()
            .filter_map(|task_id| {
                let record = self.tasks.get(&task_id)?;
                self.states
                    .validate_expectations(
                        &record.task.expected_versions,
                        format!("task.precondition.{task_id}"),
                    )
                    .err()
                    .map(|failure| (task_id, failure.error().clone()))
            })
            .collect();
        let mut rejected = 0;
        for (task_id, failure) in stale_tasks {
            self.tasks.reject_ready(&task_id, failure.clone())?;
            self.record_task_terminal_event(&task_id, "task.failed", Some(failure));
            self.wake_tasks_waiting_on(&task_id)?;
            rejected += 1;
        }
        Ok(rejected)
    }
}

fn protocol_classes_for_plan(load_plan: &RuntimeLoadPlan) -> BTreeMap<ProtocolId, ProtocolClass> {
    load_plan
        .plugins
        .iter()
        .flat_map(|plugin| plugin.provides.protocol_classes.iter())
        .map(|(protocol_id, class)| (ProtocolId::from(protocol_id.as_str()), class.clone()))
        .collect()
}
