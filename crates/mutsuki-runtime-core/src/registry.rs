use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use mutsuki_runtime_contracts::{
    ContractSurface, ERR_REGISTRY_FROZEN, ERR_REGISTRY_UNAUTHORIZED, ERR_RELOAD_BLOCKED,
    ExecutionClass, ExecutorId, HandlerBinding, InvocationMode, OrderingRequirement, PayloadLayout,
    PluginId, ProtocolClass, ProtocolId, RunnerConcurrency, RunnerDescriptor, RunnerId,
    RunnerPurity, RuntimeError, RuntimeLoadPlan, SurfaceCompatibility, SurfaceId, SurfaceOccupancy,
};

use crate::{AsyncBatchHandler, Runner, RuntimeResult};

#[derive(Default)]
pub struct RunnerRegistry {
    runners: HashMap<RunnerId, Vec<Box<dyn Runner>>>,
    async_handlers: HashMap<RunnerId, Arc<dyn AsyncBatchHandler>>,
    descriptors: HashMap<RunnerId, RunnerDescriptor>,
    descriptor_snapshot: Arc<[RunnerDescriptor]>,
    heartbeats: HashMap<RunnerId, RunnerHeartbeat>,
    capabilities: HashMap<RunnerId, RunnerCapabilityDeclaration>,
    /// Registry generation each runner's instances joined under. A targeted reload retains the
    /// runners it does not replace, so they serve dispatches of every generation since.
    introduced: HashMap<RunnerId, u64>,
    retired: HashMap<RunnerId, RetiredInstances>,
    frozen: bool,
}

/// Instances lent to a dispatch that will not come back.
struct RetiredInstances {
    count: usize,
    failure: RuntimeError,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerHeartbeat {
    pub runner_id: RunnerId,
    pub executor_id: ExecutorId,
    pub last_seen_step: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerCapabilityDeclaration {
    pub runner_id: RunnerId,
    pub protocol_ids: Vec<ProtocolId>,
    pub capacity: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HandlerBindingRegistry {
    bindings: Vec<HandlerBinding>,
}

impl HandlerBindingRegistry {
    pub fn from_load_plan(load_plan: &RuntimeLoadPlan) -> Self {
        let mut bindings: Vec<_> = load_plan
            .plugins
            .iter()
            .flat_map(|plugin| plugin.provides.handler_bindings.iter().cloned())
            .collect();
        Self::sort_bindings(&mut bindings);
        Self { bindings }
    }

    pub fn query_protocol(&self, protocol_id: impl AsRef<str>) -> Vec<&HandlerBinding> {
        let protocol_id = protocol_id.as_ref();
        // Bindings are sorted by protocol id first, so the matches are one run.
        let start = self
            .bindings
            .partition_point(|binding| binding.protocol_id.as_str() < protocol_id);
        self.bindings[start..]
            .iter()
            .take_while(|binding| binding.protocol_id == protocol_id)
            .collect()
    }

    pub fn all(&self) -> &[HandlerBinding] {
        &self.bindings
    }

    fn sort_bindings(bindings: &mut [HandlerBinding]) {
        bindings.sort_by(|a, b| {
            a.protocol_id
                .cmp(&b.protocol_id)
                .then_with(|| b.priority.cmp(&a.priority))
                .then_with(|| a.binding_id.cmp(&b.binding_id))
        });
    }
}

impl RunnerRegistry {
    pub fn register(&mut self, runner: Box<dyn Runner>) -> RuntimeResult<()> {
        if self.frozen {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_FROZEN,
                "runtime.runner_registry",
                "runner.register",
            ));
        }
        let runner_id = RunnerId::from(runner.descriptor().runner_id.as_str());
        let descriptor = normalized_descriptor(runner.descriptor().clone());
        if self.async_handlers.contains_key(&runner_id) {
            return Err(duplicate_runner(&runner_id));
        }
        if let Some(existing) = self.descriptors.get(&runner_id)
            && existing != &descriptor
        {
            return Err(duplicate_runner(&runner_id));
        }
        let runners = self.runners.entry(runner_id.clone()).or_default();
        if runners.len() >= instance_count(&descriptor) {
            return Err(duplicate_runner(&runner_id));
        }
        runners.push(runner);
        self.descriptors.insert(runner_id, descriptor);
        self.rebuild_descriptor_snapshot();
        Ok(())
    }

    pub fn register_async_handler(
        &mut self,
        handler: Arc<dyn AsyncBatchHandler>,
    ) -> RuntimeResult<()> {
        if self.frozen {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_FROZEN,
                "runtime.runner_registry",
                "async_handler.register",
            ));
        }
        let descriptor = normalized_descriptor(handler.descriptor().clone());
        let runner_id = RunnerId::from(descriptor.runner_id.as_str());
        if self.descriptors.contains_key(&runner_id)
            || self.runners.contains_key(&runner_id)
            || self.async_handlers.contains_key(&runner_id)
        {
            return Err(duplicate_runner(&runner_id));
        }
        if !matches!(
            descriptor.invocation_mode,
            InvocationMode::AsyncReentrant | InvocationMode::AsyncExclusive
        ) {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_UNAUTHORIZED,
                "runtime.runner_registry",
                format!("runner.{runner_id}.async_invocation_mode"),
            ));
        }
        self.descriptors.insert(runner_id.clone(), descriptor);
        self.async_handlers.insert(runner_id, handler);
        self.rebuild_descriptor_snapshot();
        Ok(())
    }

    pub fn unregister(
        &mut self,
        runner_id: impl AsRef<str>,
    ) -> RuntimeResult<Option<Box<dyn Runner>>> {
        let runner_id = runner_id.as_ref();
        if self.frozen {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_FROZEN,
                "runtime.runner_registry",
                format!("runner.unregister.{runner_id}"),
            ));
        }
        self.heartbeats.remove(runner_id);
        self.capabilities.remove(runner_id);
        self.retired.remove(runner_id);
        self.async_handlers.remove(runner_id);
        self.descriptors.remove(runner_id);
        self.rebuild_descriptor_snapshot();
        Ok(self
            .runners
            .remove(runner_id)
            .and_then(|mut runners| runners.pop()))
    }

    /// Seals the registry against further registration and records `generation` as the one its new
    /// runners joined under; retained runners keep theirs. That is what lets a completion that
    /// outlived a reload find its way back to the registry that handed out its runner.
    pub fn freeze(&mut self, generation: u64) {
        self.frozen = true;
        for runner_id in self.descriptors.keys() {
            self.introduced
                .entry(runner_id.clone())
                .or_insert(generation);
        }
    }

    /// Whether a dispatch of `runner_id` issued under `generation` used an instance of this
    /// registry rather than one a later reload replaced. Generation 0 means "unversioned", which
    /// is what tests and single-generation embeddings use.
    pub(crate) fn owns_dispatch(&self, runner_id: &str, generation: u64) -> bool {
        self.descriptors.contains_key(runner_id)
            && (generation == 0
                || self
                    .introduced
                    .get(runner_id)
                    .is_none_or(|introduced| *introduced <= generation))
    }

    pub(crate) fn validate_instance_counts(&self) -> RuntimeResult<()> {
        for descriptor in self.descriptors.values() {
            let expected = instance_count(descriptor);
            let actual = self
                .runners
                .get(descriptor.runner_id.as_str())
                .map(Vec::len)
                .unwrap_or_else(|| {
                    usize::from(
                        self.async_handlers
                            .contains_key(descriptor.runner_id.as_str()),
                    )
                });
            if actual != expected {
                return Err(crate::runtime_failure(
                    ERR_REGISTRY_UNAUTHORIZED,
                    "runtime.runner_registry",
                    format!(
                        "runner.{}.instances.{actual}.expected.{expected}",
                        descriptor.runner_id
                    ),
                ));
            }
        }
        Ok(())
    }

    pub fn descriptors(&self) -> Vec<mutsuki_runtime_contracts::RunnerDescriptor> {
        self.descriptor_snapshot.to_vec()
    }

    pub(crate) fn descriptor_snapshot(&self) -> Arc<[RunnerDescriptor]> {
        Arc::clone(&self.descriptor_snapshot)
    }

    pub fn descriptor(
        &self,
        runner_id: impl AsRef<str>,
    ) -> Option<mutsuki_runtime_contracts::RunnerDescriptor> {
        self.descriptors.get(runner_id.as_ref()).cloned()
    }

    pub fn runner_ids(&self) -> Vec<RunnerId> {
        self.descriptor_snapshot
            .iter()
            .map(|descriptor| RunnerId::from(descriptor.runner_id.as_str()))
            .collect()
    }

    pub fn heartbeat(
        &mut self,
        runner_id: impl AsRef<str>,
        executor_id: impl AsRef<str>,
        current_step: u64,
    ) -> RuntimeResult<RunnerHeartbeat> {
        let runner_id = runner_id.as_ref();
        if !self.descriptors.contains_key(runner_id) {
            return Err(crate::runtime_failure(
                mutsuki_runtime_contracts::ERR_RUNNER_NOT_FOUND,
                "runtime.runner_registry",
                format!("runner.heartbeat.{runner_id}"),
            ));
        }
        let heartbeat = RunnerHeartbeat {
            runner_id: runner_id.into(),
            executor_id: executor_id.as_ref().into(),
            last_seen_step: current_step,
        };
        self.heartbeats
            .insert(heartbeat.runner_id.clone(), heartbeat.clone());
        Ok(heartbeat)
    }

    pub fn runner_heartbeat(&self, runner_id: impl AsRef<str>) -> Option<&RunnerHeartbeat> {
        self.heartbeats.get(runner_id.as_ref())
    }

    pub fn declare_capability(
        &mut self,
        runner_id: impl AsRef<str>,
        protocol_ids: Vec<ProtocolId>,
        capacity: usize,
    ) -> RuntimeResult<RunnerCapabilityDeclaration> {
        let runner_id = runner_id.as_ref();
        let descriptor = self.descriptors.get(runner_id).ok_or_else(|| {
            crate::runtime_failure(
                mutsuki_runtime_contracts::ERR_RUNNER_NOT_FOUND,
                "runtime.runner_registry",
                format!("runner.capability.{runner_id}"),
            )
        })?;
        let authorized = &descriptor.accepted_protocol_ids;
        if protocol_ids
            .iter()
            .any(|protocol_id| !authorized.contains(protocol_id))
        {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_UNAUTHORIZED,
                "runtime.runner_registry",
                format!("runner.capability.{runner_id}"),
            ));
        }
        let declaration = RunnerCapabilityDeclaration {
            runner_id: runner_id.into(),
            protocol_ids,
            capacity,
        };
        self.capabilities
            .insert(declaration.runner_id.clone(), declaration.clone());
        Ok(declaration)
    }

    pub fn runner_capability(
        &self,
        runner_id: impl AsRef<str>,
    ) -> Option<&RunnerCapabilityDeclaration> {
        self.capabilities.get(runner_id.as_ref())
    }

    pub(crate) fn take_runner(&mut self, runner_id: impl AsRef<str>) -> Option<Box<dyn Runner>> {
        self.runners.get_mut(runner_id.as_ref())?.pop()
    }

    pub(crate) fn available_dispatch_instances(&self, runner_id: impl AsRef<str>) -> usize {
        let runner_id = runner_id.as_ref();
        if self.async_handlers.contains_key(runner_id) {
            usize::MAX
        } else {
            self.runners.get(runner_id).map_or(0, Vec::len)
        }
    }

    /// Returns a borrowed runner instance to the dispatch pool.
    ///
    /// Hands the instance back to the caller instead when it does not belong here. A dispatch can
    /// outlive the reload that replaced its registry, and parking that stale instance in the live
    /// pool would let the next claim dispatch work to a plugin generation the LoadPlan has already
    /// retired. The caller is expected to dispose whatever comes back.
    #[must_use = "a rejected runner instance must be disposed, not dropped silently"]
    pub(crate) fn put_runner(
        &mut self,
        runner: Box<dyn Runner>,
        instance_generation: u64,
    ) -> Option<Box<dyn Runner>> {
        let runner_id = RunnerId::from(runner.descriptor().runner_id.as_str());
        if !self.owns_dispatch(runner_id.as_str(), instance_generation) {
            return Some(runner);
        }
        self.runners.entry(runner_id).or_default().push(runner);
        None
    }

    /// Notes that an instance lent to a dispatch will not come back, and why.
    pub(crate) fn retire_instance(&mut self, runner_id: RunnerId, failure: RuntimeError) {
        self.retired
            .entry(runner_id)
            .and_modify(|retired| retired.count += 1)
            .or_insert(RetiredInstances { count: 1, failure });
    }

    /// Why no instance of a runner is left, if that is so.
    pub(crate) fn retirement(&self, descriptor: &RunnerDescriptor) -> Option<&RuntimeError> {
        self.retired
            .get(&descriptor.runner_id)
            .filter(|retired| retired.count >= instance_count(descriptor))
            .map(|retired| &retired.failure)
    }

    pub(crate) fn has_retired_instances(&self) -> bool {
        !self.retired.is_empty()
    }

    pub(crate) fn async_handler(
        &self,
        runner_id: impl AsRef<str>,
    ) -> Option<Arc<dyn AsyncBatchHandler>> {
        self.async_handlers.get(runner_id.as_ref()).cloned()
    }

    pub(crate) fn partition_by_plugins(
        mut self,
        plugin_ids: &std::collections::BTreeSet<PluginId>,
    ) -> (Self, Self) {
        let mut retained = Self::default();
        let mut selected = Self::default();
        let descriptors = std::mem::take(&mut self.descriptors);
        for (runner_id, descriptor) in descriptors {
            let target = if plugin_ids.contains(descriptor.plugin_id.as_str()) {
                &mut selected
            } else {
                &mut retained
            };
            if let Some(runners) = self.runners.remove(&runner_id) {
                target.runners.insert(runner_id.clone(), runners);
            }
            if let Some(handler) = self.async_handlers.remove(&runner_id) {
                target.async_handlers.insert(runner_id.clone(), handler);
            }
            if let Some(heartbeat) = self.heartbeats.remove(&runner_id) {
                target.heartbeats.insert(runner_id.clone(), heartbeat);
            }
            if let Some(capability) = self.capabilities.remove(&runner_id) {
                target.capabilities.insert(runner_id.clone(), capability);
            }
            if let Some(introduced) = self.introduced.remove(&runner_id) {
                target.introduced.insert(runner_id.clone(), introduced);
            }
            if let Some(retired) = self.retired.remove(&runner_id) {
                target.retired.insert(runner_id.clone(), retired);
            }
            target.descriptors.insert(runner_id, descriptor);
        }
        retained.rebuild_descriptor_snapshot();
        selected.rebuild_descriptor_snapshot();
        (retained, selected)
    }

    pub(crate) fn absorb(&mut self, mut other: Self) {
        for runner_id in other.descriptors.keys() {
            self.introduced.remove(runner_id);
            self.retired.remove(runner_id);
        }
        self.introduced
            .extend(std::mem::take(&mut other.introduced));
        self.runners.extend(std::mem::take(&mut other.runners));
        self.async_handlers
            .extend(std::mem::take(&mut other.async_handlers));
        self.descriptors
            .extend(std::mem::take(&mut other.descriptors));
        self.heartbeats
            .extend(std::mem::take(&mut other.heartbeats));
        self.capabilities
            .extend(std::mem::take(&mut other.capabilities));
        self.rebuild_descriptor_snapshot();
    }

    fn rebuild_descriptor_snapshot(&mut self) {
        let mut descriptors = self.descriptors.values().cloned().collect::<Vec<_>>();
        descriptors.sort_by(|left, right| left.runner_id.cmp(&right.runner_id));
        self.descriptor_snapshot = descriptors.into();
    }

    pub fn cancel_runner(
        &mut self,
        runner_id: impl AsRef<str>,
        invocation_id: &str,
    ) -> RuntimeResult<()> {
        let runner_id = runner_id.as_ref();
        let runner = self
            .runners
            .get_mut(runner_id)
            .and_then(|runners| runners.last_mut())
            .ok_or_else(|| {
                crate::runtime_failure(
                    mutsuki_runtime_contracts::ERR_RUNNER_NOT_FOUND,
                    "runtime.runner_registry",
                    format!("runner.cancel.{runner_id}"),
                )
            })?;
        runner.cancel(invocation_id)
    }

    pub fn dispose_all(&mut self) -> RuntimeResult<DisposeBag> {
        let mut bag = DisposeBag::default();
        for runners in self.runners.values_mut() {
            for runner in runners {
                runner.dispose()?;
                bag.disposed
                    .push(RunnerId::from(runner.descriptor().runner_id.as_str()));
            }
        }
        for handler in self.async_handlers.values() {
            if let Some(management) = handler.management_handle() {
                management.dispose()?;
            }
            bag.disposed
                .push(RunnerId::from(handler.descriptor().runner_id.as_str()));
        }
        Ok(bag)
    }
}

fn normalized_descriptor(mut descriptor: RunnerDescriptor) -> RunnerDescriptor {
    descriptor.accepted_protocol_ids.sort();
    descriptor.accepted_protocol_ids.dedup();
    descriptor
}

fn instance_count(descriptor: &RunnerDescriptor) -> usize {
    match descriptor.concurrency {
        RunnerConcurrency::Sharded { instances } => instances,
        _ => 1,
    }
}

fn duplicate_runner(runner_id: impl std::fmt::Display) -> crate::RuntimeFailure {
    crate::runtime_failure(
        ERR_REGISTRY_UNAUTHORIZED,
        "runtime.runner_registry",
        format!("runner.{runner_id}.duplicate"),
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisposeBag {
    pub disposed: Vec<RunnerId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginGenerationPhase {
    ShadowStarting,
    Active,
    Draining,
    Disposed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginGenerationState {
    pub plugin_id: PluginId,
    pub generation: u64,
    pub phase: PluginGenerationPhase,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RegistrySnapshot {
    pub generation: u64,
    pub frozen: bool,
    pub runners: Vec<mutsuki_runtime_contracts::RunnerDescriptor>,
    pub handler_bindings: Vec<HandlerBinding>,
    pub surfaces: Vec<ContractSurface>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractChange {
    pub surface_id: SurfaceId,
    pub compatibility: SurfaceCompatibility,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadDecision {
    pub changes: Vec<ContractChange>,
    pub blocked: bool,
}

pub fn validate_runtime_descriptors(
    load_plan: &RuntimeLoadPlan,
    runners: &[RunnerDescriptor],
) -> RuntimeResult<()> {
    let planned: Vec<_> = load_plan
        .plugins
        .iter()
        .flat_map(|plugin| plugin.provides.runners.iter())
        .collect();
    for runner in &planned {
        validate_runner_privilege(runner)?;
        validate_runner_protocol_classes(load_plan, runner)?;
    }
    for runner in runners {
        let Some(planned_runner) = planned
            .iter()
            .find(|planned_runner| planned_runner.runner_id == runner.runner_id)
        else {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_UNAUTHORIZED,
                "runtime.load_plan",
                format!("runner.{}", runner.runner_id),
            ));
        };
        if planned_runner.invocation_mode != runner.invocation_mode
            || planned_runner.concurrency != runner.concurrency
        {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_UNAUTHORIZED,
                "runtime.load_plan",
                format!("runner.{}.invocation", runner.runner_id),
            ));
        }
        validate_runner_privilege(runner)?;
        validate_runner_protocol_classes(load_plan, runner)?;
    }
    validate_handler_bindings(load_plan)?;
    Ok(())
}

fn validate_runner_protocol_classes(
    load_plan: &RuntimeLoadPlan,
    runner: &RunnerDescriptor,
) -> RuntimeResult<()> {
    for protocol_id in &runner.accepted_protocol_ids {
        let class = load_plan
            .plugins
            .iter()
            .find_map(|plugin| plugin.provides.protocol_classes.get(protocol_id.as_str()))
            .ok_or_else(|| {
                crate::runtime_failure(
                    ERR_REGISTRY_UNAUTHORIZED,
                    "runtime.load_plan.protocol_class",
                    format!("runner.{}.protocol.{protocol_id}.unknown", runner.runner_id),
                )
            })?;
        let matches_purity = matches!(
            (&runner.purity, class),
            (RunnerPurity::Pure, ProtocolClass::Domain)
                | (RunnerPurity::Effectful, ProtocolClass::Effect)
                | (RunnerPurity::Committer, ProtocolClass::Core)
                | (RunnerPurity::Committer, ProtocolClass::Control)
        );
        if !matches_purity
            || (class == &ProtocolClass::Control
                && runner.execution_class != ExecutionClass::Control)
        {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_UNAUTHORIZED,
                "runtime.load_plan.protocol_class",
                format!(
                    "runner.{}.protocol.{protocol_id}.purity_conflict",
                    runner.runner_id
                ),
            ));
        }
    }
    Ok(())
}

fn validate_runner_privilege(runner: &RunnerDescriptor) -> RuntimeResult<()> {
    if runner.purity == RunnerPurity::Committer && runner.runner_id != "core.kernel" {
        return Err(crate::runtime_failure(
            ERR_REGISTRY_UNAUTHORIZED,
            "runtime.load_plan",
            format!("runner.{}.committer", runner.runner_id),
        ));
    }
    if runner.execution_class == ExecutionClass::Control && runner.runner_id != "core.kernel" {
        return Err(crate::runtime_failure(
            ERR_REGISTRY_UNAUTHORIZED,
            "runtime.load_plan",
            format!("runner.{}.control", runner.runner_id),
        ));
    }
    validate_runner_batch_capabilities(runner)?;
    Ok(())
}

fn validate_runner_batch_capabilities(runner: &RunnerDescriptor) -> RuntimeResult<()> {
    let declared_batches = runner.concurrency.max_inflight_batches();
    let declared_entries = runner
        .concurrency
        .max_inflight_entries(runner.batch.max_batch_entries);
    if runner.batch.preferred_batch_size == 0
        || runner.batch.max_batch_entries == 0
        || runner.batch.max_entry_concurrency == 0
        || runner.batch.max_inflight_batches == 0
        || runner.batch.max_inflight_batches != declared_batches
        || declared_batches == 0
        || declared_entries == 0
        || runner.batch.preferred_batch_size > runner.batch.max_batch_entries
        || runner.batch.max_entry_concurrency > runner.batch.max_batch_entries
    {
        return Err(crate::runtime_failure(
            ERR_REGISTRY_UNAUTHORIZED,
            "runtime.load_plan",
            format!("runner.{}.batch", runner.runner_id),
        ));
    }
    let invocation_matches_concurrency = matches!(
        (&runner.invocation_mode, &runner.concurrency),
        (InvocationMode::SyncExclusive, RunnerConcurrency::Exclusive)
            | (
                InvocationMode::SyncExclusive,
                RunnerConcurrency::Sharded { .. }
            )
            | (InvocationMode::AsyncExclusive, RunnerConcurrency::Exclusive)
            | (
                InvocationMode::AsyncReentrant,
                RunnerConcurrency::Reentrant { .. }
            )
            | (
                InvocationMode::ExternalProcess,
                RunnerConcurrency::Exclusive
            )
            | (
                InvocationMode::ExternalProcess,
                RunnerConcurrency::Sharded { .. }
            )
    );
    if !invocation_matches_concurrency {
        return Err(crate::runtime_failure(
            ERR_REGISTRY_UNAUTHORIZED,
            "runtime.load_plan",
            format!("runner.{}.concurrency", runner.runner_id),
        ));
    }
    if runner.payload.layouts.is_empty()
        || !runner
            .payload
            .layouts
            .iter()
            .any(|layout| layout == &runner.payload.preferred_layout)
        || !runner
            .payload
            .layouts
            .iter()
            .any(|layout| layout == &PayloadLayout::Row)
    {
        return Err(crate::runtime_failure(
            ERR_REGISTRY_UNAUTHORIZED,
            "runtime.load_plan",
            format!("runner.{}.payload", runner.runner_id),
        ));
    }
    match &runner.ordering.default {
        OrderingRequirement::StrictSequence { .. } if !runner.ordering.supports_sequence => {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_UNAUTHORIZED,
                "runtime.load_plan",
                format!("runner.{}.ordering.sequence", runner.runner_id),
            ));
        }
        OrderingRequirement::SameResourceOrder { .. }
            if !runner.ordering.supports_same_resource_order =>
        {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_UNAUTHORIZED,
                "runtime.load_plan",
                format!("runner.{}.ordering.resource", runner.runner_id),
            ));
        }
        _ => {}
    }
    Ok(())
}

fn validate_handler_bindings(load_plan: &RuntimeLoadPlan) -> RuntimeResult<()> {
    let runners: Vec<_> = load_plan
        .plugins
        .iter()
        .flat_map(|plugin| plugin.provides.runners.iter())
        .collect();

    for binding in load_plan
        .plugins
        .iter()
        .flat_map(|plugin| plugin.provides.handler_bindings.iter())
    {
        if !runners
            .iter()
            .any(|runner| runner_accepts_protocol(runner, &binding.target_protocol_id))
        {
            return Err(crate::runtime_failure(
                ERR_REGISTRY_UNAUTHORIZED,
                "runtime.load_plan",
                format!(
                    "handler_binding.{}.target_protocol_id.{}",
                    binding.binding_id, binding.target_protocol_id
                ),
            ));
        }
        if let Some(runner_hint) = &binding.target_runner_hint {
            let Some(runner) = runners
                .iter()
                .find(|runner| runner.runner_id == *runner_hint)
            else {
                return Err(crate::runtime_failure(
                    ERR_REGISTRY_UNAUTHORIZED,
                    "runtime.load_plan",
                    format!(
                        "handler_binding.{}.target_runner_hint.{}",
                        binding.binding_id, runner_hint
                    ),
                ));
            };
            if !runner_accepts_protocol(runner, &binding.target_protocol_id) {
                return Err(crate::runtime_failure(
                    ERR_REGISTRY_UNAUTHORIZED,
                    "runtime.load_plan",
                    format!(
                        "handler_binding.{}.target_runner_hint.{}.target_protocol_id.{}",
                        binding.binding_id, runner_hint, binding.target_protocol_id
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn runner_accepts_protocol(
    runner: &mutsuki_runtime_contracts::RunnerDescriptor,
    protocol_id: impl AsRef<str>,
) -> bool {
    let protocol_id = protocol_id.as_ref();
    runner
        .accepted_protocol_ids
        .iter()
        .any(|accepted| accepted == protocol_id)
}

pub fn compare_surfaces(
    old: &[ContractSurface],
    new: &[ContractSurface],
    occupancy: &[SurfaceOccupancy],
) -> RuntimeResult<ReloadDecision> {
    let old_by_id: BTreeMap<_, _> = old
        .iter()
        .map(|surface| (surface.surface_id.clone(), surface))
        .collect();
    let new_by_id: BTreeMap<_, _> = new
        .iter()
        .map(|surface| (surface.surface_id.clone(), surface))
        .collect();
    let occupancy_by_id: BTreeMap<_, _> = occupancy
        .iter()
        .map(|item| (item.surface_id.clone(), item))
        .collect();

    let mut changes = Vec::new();
    for (surface_id, old_surface) in &old_by_id {
        match new_by_id.get(surface_id) {
            Some(new_surface) if new_surface.fingerprint == old_surface.fingerprint => {
                changes.push(ContractChange {
                    surface_id: surface_id.clone(),
                    compatibility: if new_surface.deprecated && !old_surface.deprecated {
                        SurfaceCompatibility::Deprecated
                    } else {
                        SurfaceCompatibility::Identical
                    },
                });
            }
            Some(_) => changes.push(ContractChange {
                surface_id: surface_id.clone(),
                compatibility: SurfaceCompatibility::Breaking,
            }),
            None => {
                let zero = occupancy_by_id
                    .get(surface_id)
                    .is_none_or(|occupancy| occupancy.is_zero());
                if !zero {
                    return Err(crate::runtime_failure(
                        ERR_RELOAD_BLOCKED,
                        "runtime.reload",
                        format!("surface.remove.{surface_id}"),
                    ));
                }
                changes.push(ContractChange {
                    surface_id: surface_id.clone(),
                    compatibility: SurfaceCompatibility::Removed,
                });
            }
        }
    }
    for surface_id in new_by_id.keys() {
        if !old_by_id.contains_key(surface_id) {
            changes.push(ContractChange {
                surface_id: surface_id.clone(),
                compatibility: SurfaceCompatibility::Additive,
            });
        }
    }
    let blocked = changes
        .iter()
        .any(|change| change.compatibility == SurfaceCompatibility::Breaking);
    Ok(ReloadDecision { changes, blocked })
}
