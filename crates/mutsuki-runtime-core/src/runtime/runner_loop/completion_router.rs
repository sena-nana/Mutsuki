use std::collections::HashMap;

use mutsuki_runtime_contracts::{
    BatchEntry, CompletionBatch, EntryCompletion, RunnerDescriptor, RuntimeError, TaskLease,
};

use crate::RuntimeResult;

use super::{CoreRuntime, RunnerCompletion, RunnerLoopReport};

pub(super) fn complete_runner_dispatch(
    runtime: &mut CoreRuntime,
    completion: RunnerCompletion,
) -> RuntimeResult<RunnerLoopReport> {
    let runner_id = completion
        .runner
        .as_ref()
        .map(|runner| runner.descriptor().runner_id.as_str())
        .or_else(|| {
            completion
                .task_leases
                .first()
                .map(|lease| lease.runner_id.as_str())
        })
        .ok_or_else(|| {
            crate::runtime_failure(
                mutsuki_runtime_contracts::ERR_RUNNER_NOT_FOUND,
                "runtime.runner_loop",
                format!("batch.{}.runner", completion.batch_id),
            )
        })?;
    // Route against the generation the dispatch was issued under. After a reload the active
    // registry may no longer declare this runner, and the borrowed instance belongs to the
    // draining registry that is waiting on exactly this completion before it can dispose.
    let dispatch_generation = completion
        .task_leases
        .first()
        .map_or(0, |lease| lease.registry_generation);
    let descriptors = runtime.descriptors_for_dispatch(runner_id, dispatch_generation);
    let descriptor = descriptors
        .iter()
        .find(|descriptor| descriptor.runner_id == runner_id)
        .ok_or_else(|| {
            crate::runtime_failure(
                mutsuki_runtime_contracts::ERR_RUNNER_NOT_FOUND,
                "runtime.runner_loop",
                format!("batch.{}.runner", completion.batch_id),
            )
        })?;
    // `descriptors` is an owned `Arc` snapshot, so borrowing from it needs no
    // per-completion clone of the descriptor.
    let result = completion.result;
    if let Some(runner) = completion.runner
        && let Some(mut rejected) = runtime
            .registry_for_dispatch(descriptor.runner_id.as_str(), dispatch_generation)
            .put_runner(runner, dispatch_generation)
    {
        rejected.dispose()?;
    }
    let result = match result {
        Ok(result) => result,
        Err(failure) => {
            let completed = super::failure_reporting::fail_runner_dispatches(
                runtime,
                &completion.task_leases,
                failure.error().clone(),
            )?;
            return Ok(RunnerLoopReport {
                claimed_tasks: 0,
                completed_tasks: completed,
            });
        }
    };
    if result.batch_id != completion.batch_id {
        let failure = batch_claim_conflict(format!("batch.result.{}", result.batch_id));
        let completed = super::failure_reporting::fail_runner_dispatches(
            runtime,
            &completion.task_leases,
            failure,
        )?;
        return Ok(RunnerLoopReport {
            claimed_tasks: 0,
            completed_tasks: completed,
        });
    }
    let completed = route_completion_batch(
        runtime,
        descriptor,
        &completion.task_leases,
        &completion.expected_entries,
        result,
    )?;
    Ok(RunnerLoopReport {
        claimed_tasks: 0,
        completed_tasks: completed,
    })
}

fn route_completion_batch(
    runtime: &mut CoreRuntime,
    descriptor: &RunnerDescriptor,
    leases: &[TaskLease],
    expected_entries: &[BatchEntry],
    batch: CompletionBatch,
) -> RuntimeResult<usize> {
    let mut leases_by_task = HashMap::new();
    for lease in leases {
        leases_by_task.insert(lease.task_id.as_str(), lease);
    }
    let mut expected_entries_by_id = HashMap::new();
    for (index, entry) in expected_entries.iter().enumerate() {
        if expected_entries_by_id
            .insert(entry.entry_id.as_str(), index)
            .is_some()
            || !leases_by_task.contains_key(entry.task_id.as_str())
        {
            return super::failure_reporting::fail_runner_dispatches(
                runtime,
                leases,
                batch_claim_conflict(format!("batch.entry.expected.{}", entry.entry_id)),
            );
        }
    }
    let mut completions_by_entry = (0..expected_entries.len())
        .map(|_| None)
        .collect::<Vec<Option<EntryCompletion>>>();
    for completion in batch.results {
        let Some(index) = expected_entries_by_id
            .get(completion.entry_id.as_str())
            .copied()
        else {
            return super::failure_reporting::fail_runner_dispatches(
                runtime,
                leases,
                batch_claim_conflict(format!("batch.entry.{}", completion.entry_id)),
            );
        };
        let entry = &expected_entries[index];
        if entry.task_id != completion.task_id
            || !leases_by_task.contains_key(completion.task_id.as_str())
        {
            return super::failure_reporting::fail_runner_dispatches(
                runtime,
                leases,
                batch_claim_conflict(format!("batch.entry.{}", completion.entry_id)),
            );
        }
        if completions_by_entry[index].replace(completion).is_some() {
            return super::failure_reporting::fail_runner_dispatches(
                runtime,
                leases,
                batch_claim_conflict(format!("batch.entry.{}", entry.entry_id)),
            );
        }
    }
    let mut completed = 0;
    let mut rejection = None;
    for (index, entry) in expected_entries.iter().enumerate() {
        let Some(lease) = leases_by_task.get(entry.task_id.as_str()) else {
            return super::failure_reporting::fail_runner_dispatches(
                runtime,
                leases,
                batch_claim_conflict(format!("batch.entry.expected.{}", entry.entry_id)),
            );
        };
        let Some(completion) = completions_by_entry[index].take() else {
            completed += super::failure_reporting::fail_runner_dispatch(
                runtime,
                lease,
                batch_claim_conflict(format!("batch.missing.{}", entry.entry_id)),
            )?;
            continue;
        };
        match route_entry_completion(runtime, descriptor, lease, completion) {
            Ok(count) => completed += count,
            // A result that Core refuses says nothing about the rest of the batch.
            Err(failure) => {
                // Its own task is tried again when the lease expires, if it ever does.
                if lease.expires_at_step.is_none() {
                    completed += super::failure_reporting::fail_runner_dispatch(
                        runtime,
                        lease,
                        failure.error().clone(),
                    )?;
                }
                rejection.get_or_insert(failure);
            }
        }
    }
    rejection.map_or(Ok(completed), Err)
}

fn route_entry_completion(
    runtime: &mut CoreRuntime,
    descriptor: &RunnerDescriptor,
    lease: &TaskLease,
    completion: EntryCompletion,
) -> RuntimeResult<usize> {
    if let Some(completed) =
        super::failure_reporting::finalize_requested_cancellation(runtime, lease)?
    {
        return Ok(completed);
    }
    if let Some(error) = completion.error {
        return super::failure_reporting::fail_runner_dispatch(runtime, lease, error);
    }
    let Some(result) = completion.result else {
        return super::failure_reporting::fail_runner_dispatch(
            runtime,
            lease,
            batch_claim_conflict(format!("batch.entry.empty.{}", completion.entry_id)),
        );
    };
    if result.task_id != lease.task_id || completion.task_id != lease.task_id {
        return super::failure_reporting::fail_runner_dispatch(
            runtime,
            lease,
            batch_claim_conflict(format!("task.result.{}", result.task_id)),
        );
    }
    match runtime.route_result(descriptor, lease, result) {
        Ok(count) => Ok(count),
        // The history may have dropped the task if it ended before its batch.
        Err(failure)
            if is_stale_completion_conflict(failure.error())
                || runtime.tasks.get(&lease.task_id).is_none() =>
        {
            runtime.tasks.record_stale_result_rejection();
            super::failure_reporting::record_rejected_runner_result(
                runtime,
                lease.task_id.clone(),
                failure.error().clone(),
            );
            Ok(0)
        }
        Err(failure) => Err(failure),
    }
}

fn batch_claim_conflict(route: String) -> RuntimeError {
    crate::runtime_error(
        mutsuki_runtime_contracts::ERR_TASK_CLAIM_CONFLICT,
        "runtime.runner_loop",
        route,
    )
}

fn is_stale_completion_conflict(error: &RuntimeError) -> bool {
    error.code == mutsuki_runtime_contracts::ERR_TASK_CLAIM_CONFLICT
        && error.route.starts_with("task.route.")
}
