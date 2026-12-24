use std::collections::hash_map::Entry;

use mutsuki_runtime_contracts::{
    CancelPolicy, ERR_TASK_CLAIM_CONFLICT, TaskAwait, TaskId, TaskLease, WakeCondition,
};

use super::{TaskPool, transitions};

pub(super) fn wait_on_task(
    task_pool: &mut TaskPool,
    lease: &TaskLease,
    current_step: u64,
    task_await: TaskAwait,
) -> crate::RuntimeResult<()> {
    if task_await.parent_task_id != lease.task_id {
        return Err(crate::runtime_failure(
            ERR_TASK_CLAIM_CONFLICT,
            "runtime.task_pool",
            format!("task.await.parent.{}", lease.task_id),
        ));
    }
    {
        let parent_record = task_pool.record(&lease.task_id)?;
        transitions::validate_record_lease(parent_record, lease, current_step, "wait")?;
        let child_record = task_pool.record(&task_await.child.task_id)?;
        validate_task_await_child(parent_record, child_record, &task_await)?;
    }
    let ready_at_step = ready_step_for_wait(&task_await);
    task_pool.mutate_record_indexed(&lease.task_id, |record| {
        transitions::validate_record_lease(record, lease, current_step, "wait")?;
        record.status = mutsuki_runtime_contracts::TaskStatus::Waiting;
        let task = std::sync::Arc::make_mut(&mut record.task);
        task.ready_at_step = ready_at_step;
        task.continuation_ref = Some(task_await.continuation.continuation.ref_id.clone());
        transitions::release_record_lease(record);
        Ok(())
    })?;
    task_pool.statistics.record_status_transition(
        Some(&mutsuki_runtime_contracts::TaskStatus::Running),
        Some(&mutsuki_runtime_contracts::TaskStatus::Waiting),
    );
    transitions::record_attempt_finished(task_pool, lease, current_step);
    retain_for_parent(
        task_pool,
        &lease.task_id,
        [task_await.child.task_id.clone()],
        &task_await.cancel_policy,
    );
    task_pool
        .waits_by_child
        .entry(task_await.child.task_id.clone())
        .or_default()
        .push(task_await.clone());
    task_pool
        .waits_by_parent
        .entry(lease.task_id.clone())
        .or_default()
        .push(task_await);
    Ok(())
}

/// Keeps the records of `children` out of the terminal history until `parent_task_id` ends.
///
/// The wait link only lasts until the child finishes, which is before the parent reads the
/// outcome, and it names one child of a batch.
pub(super) fn retain_for_parent(
    task_pool: &mut TaskPool,
    parent_task_id: &TaskId,
    children: impl IntoIterator<Item = TaskId>,
    cancel_policy: &CancelPolicy,
) {
    let retained = task_pool
        .retained_by_parent
        .entry(parent_task_id.clone())
        .or_default();
    for child in children {
        if retained
            .insert(child.clone(), cancel_policy.clone())
            .is_some()
        {
            continue;
        }
        let parents = task_pool
            .retaining_parents
            .entry(child.clone())
            .or_default();
        *parents += 1;
        // Only a child that had ended before anyone awaited it can be in the history already.
        let already_ended = *parents == 1
            && task_pool
                .tasks
                .get(&child)
                .is_some_and(|record| transitions::is_terminal_status(&record.status));
        if already_ended {
            task_pool.terminal_order.retain(|ended| ended != &child);
        }
    }
}

/// Ends the retention held by a finished parent and returns the children nobody retains any more.
pub(super) fn release_children(task_pool: &mut TaskPool, parent_task_id: &TaskId) -> Vec<TaskId> {
    let mut released = Vec::new();
    for child in task_pool
        .retained_by_parent
        .remove(parent_task_id)
        .unwrap_or_default()
        .into_keys()
    {
        if let Entry::Occupied(mut parents) = task_pool.retaining_parents.entry(child.clone()) {
            *parents.get_mut() -= 1;
            if *parents.get() == 0 {
                parents.remove();
                released.push(child);
            }
        }
    }
    released
}

pub(super) fn cascade_children(
    task_pool: &TaskPool,
    parent_task_id: impl AsRef<str>,
) -> Vec<TaskId> {
    task_pool
        .retained_by_parent
        .get(parent_task_id.as_ref())
        .into_iter()
        .flatten()
        .filter(|(child, cancel_policy)| {
            **cancel_policy == CancelPolicy::Cascade
                && task_pool
                    .tasks
                    .get(*child)
                    .is_some_and(|record| !transitions::is_terminal_status(&record.status))
        })
        .map(|(child, _)| child.clone())
        .collect()
}

pub(super) fn awaits_for_parent(task_pool: &TaskPool, task_id: impl AsRef<str>) -> Vec<TaskAwait> {
    task_pool
        .waits_by_parent
        .get(task_id.as_ref())
        .cloned()
        .unwrap_or_default()
}

pub(super) fn take_waits_for_child(
    task_pool: &mut TaskPool,
    child_task_id: impl AsRef<str>,
) -> Vec<TaskAwait> {
    let child_task_id = child_task_id.as_ref();
    let waits = task_pool
        .waits_by_child
        .remove(child_task_id)
        .unwrap_or_default();
    for task_await in &waits {
        let remove_parent = if let Some(parent_waits) = task_pool
            .waits_by_parent
            .get_mut(&task_await.parent_task_id)
        {
            parent_waits.retain(|item| item.child.task_id != child_task_id);
            parent_waits.is_empty()
        } else {
            false
        };
        if remove_parent {
            task_pool.waits_by_parent.remove(&task_await.parent_task_id);
        }
    }
    waits
}

pub(super) fn remove_waits_for_parent(task_pool: &mut TaskPool, parent_task_id: impl AsRef<str>) {
    let parent_task_id = parent_task_id.as_ref();
    let waits = task_pool
        .waits_by_parent
        .remove(parent_task_id)
        .unwrap_or_default();
    for task_await in waits {
        let remove_child = if let Some(child_waits) =
            task_pool.waits_by_child.get_mut(&task_await.child.task_id)
        {
            child_waits.retain(|item| item.parent_task_id != parent_task_id);
            child_waits.is_empty()
        } else {
            false
        };
        if remove_child {
            task_pool.waits_by_child.remove(&task_await.child.task_id);
        }
    }
}

fn validate_task_await_child(
    parent_record: &super::TaskRecord,
    child_record: &super::TaskRecord,
    task_await: &TaskAwait,
) -> crate::RuntimeResult<()> {
    let child = &task_await.child;
    let child_matches_handle = child.protocol_id == child_record.task.protocol_id
        && child.target_binding_id == child_record.task.target_binding_id
        && child.trace_id == child_record.task.trace_id
        && child.correlation_id == child_record.task.correlation_id;
    let child_inherits_parent_context = child_record.task.trace_id == parent_record.task.trace_id
        && child_record.task.correlation_id == parent_record.task.correlation_id;
    if child_matches_handle && child_inherits_parent_context {
        return Ok(());
    }
    Err(crate::runtime_failure(
        ERR_TASK_CLAIM_CONFLICT,
        "runtime.task_pool",
        format!("task.await.child_descriptor.{}", task_await.parent_task_id),
    ))
}

fn ready_step_for_wait(task_await: &TaskAwait) -> Option<u64> {
    match &task_await.continuation.wake {
        Some(WakeCondition::Timer { ready_at_step })
        | Some(WakeCondition::RetryAfter { ready_at_step }) => Some(*ready_at_step),
        _ => None,
    }
}
