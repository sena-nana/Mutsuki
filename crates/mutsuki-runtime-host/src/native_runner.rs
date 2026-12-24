use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use mutsuki_runtime_contracts::{
    BatchEntry, CompletionBatch, EntryCompletion, RunnerContext, RunnerDescriptor, RunnerResult,
    RunnerStatus, Task, TaskId, WorkBatch,
};
use mutsuki_runtime_core::{Runner, RunnerManagementHandle, RuntimeResult};

type NativeEntryHandler = Box<dyn FnMut(RunnerContext, Task) -> RuntimeResult<RunnerResult> + Send>;
type BorrowedNativeEntryHandler =
    Box<dyn FnMut(&RunnerContext, &Task) -> RuntimeResult<RunnerResult> + Send>;
type CancellableNativeEntryHandler =
    Box<dyn FnMut(RunnerContext, Task, CancellationProbe) -> RuntimeResult<RunnerResult> + Send>;
type BorrowedCancellableNativeEntryHandler =
    Box<dyn FnMut(&RunnerContext, &Task, &CancellationProbe) -> RuntimeResult<RunnerResult> + Send>;

enum NativeHandler {
    Owned(NativeEntryHandler),
    Borrowed(BorrowedNativeEntryHandler),
    CancellableOwned(CancellableNativeEntryHandler),
    CancellableBorrowed(BorrowedCancellableNativeEntryHandler),
}

/// Host-local cooperative cancellation state for one entry of an in-process invocation.
///
/// This probe is deliberately not part of `RunnerContext` or any wire contract.
/// Native domain code should query it immediately before irreversible side
/// effects and periodically while performing long-running work.
#[derive(Clone, Debug)]
pub struct CancellationProbe {
    batch: Arc<BatchCancellation>,
    entry: usize,
}

impl CancellationProbe {
    pub fn is_cancelled(&self) -> bool {
        self.batch.is_cancelled(self.entry)
    }
}

/// What was cancelled of one invocation: everything, or single entries by task id.
#[derive(Debug, Default)]
struct BatchCancellation {
    invocation_id: String,
    task_ids: Vec<TaskId>,
    /// The entry the handler works on now.
    current: AtomicUsize,
    whole: AtomicBool,
    /// Lets an entry check stay lock-free until a single entry is cancelled.
    any_entry: AtomicBool,
    entries: Mutex<BTreeSet<String>>,
}

impl BatchCancellation {
    fn is_cancelled(&self, entry: usize) -> bool {
        self.whole.load(Ordering::Acquire)
            || (self.any_entry.load(Ordering::Acquire)
                && self
                    .entries
                    .lock()
                    .expect("native cancellation entries lock poisoned")
                    .contains(self.task_ids[entry].as_str()))
    }

    fn request(&self, invocation_or_task_id: &str) {
        if invocation_or_task_id == self.invocation_id {
            self.whole.store(true, Ordering::Release);
            return;
        }
        self.entries
            .lock()
            .expect("native cancellation entries lock poisoned")
            .insert(invocation_or_task_id.into());
        self.any_entry.store(true, Ordering::Release);
    }
}

/// A runner instance works on one batch at a time.
#[derive(Debug, Default)]
struct NativeCancellations {
    active: Option<Arc<BatchCancellation>>,
    /// Requests for a dispatched batch that its worker has not begun yet.
    early: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct NativeCancellationRegistry(Mutex<NativeCancellations>);

impl NativeCancellationRegistry {
    fn state(&self) -> MutexGuard<'_, NativeCancellations> {
        self.0
            .lock()
            .expect("native cancellation registry lock poisoned")
    }

    fn begin(&self, invocation_id: &str, entries: &[BatchEntry]) -> Arc<BatchCancellation> {
        let mut state = self.state();
        let batch = Arc::new(BatchCancellation {
            invocation_id: invocation_id.into(),
            task_ids: entries.iter().map(|entry| entry.task_id.clone()).collect(),
            ..Default::default()
        });
        for early in std::mem::take(&mut state.early) {
            if early == invocation_id || entries.iter().any(|entry| entry.task_id == early) {
                batch.request(&early);
            }
        }
        state.active = Some(batch.clone());
        batch
    }

    fn request(&self, invocation_or_task_id: &str) {
        let mut state = self.state();
        match &state.active {
            Some(batch) => batch.request(invocation_or_task_id),
            None => {
                state.early.insert(invocation_or_task_id.into());
            }
        }
    }

    fn finish(&self) {
        self.state().active = None;
    }

    fn clear(&self) {
        *self.state() = NativeCancellations::default();
    }
}

impl RunnerManagementHandle for NativeCancellationRegistry {
    fn cancel(&self, invocation_id: &str) -> RuntimeResult<()> {
        self.request(invocation_id);
        Ok(())
    }

    fn cancels_in_process(&self) -> bool {
        true
    }

    fn has_let_go(&self, task_id: &str) -> bool {
        self.state().active.as_ref().is_none_or(|batch| {
            let current = batch.task_ids.get(batch.current.load(Ordering::Acquire));
            current.is_none_or(|current| current != task_id)
        })
    }

    fn dispose(&self) -> RuntimeResult<()> {
        self.clear();
        Ok(())
    }
}

pub struct NativeRunner {
    descriptor: RunnerDescriptor,
    handler: NativeHandler,
    cancellations: Arc<NativeCancellationRegistry>,
}

impl NativeRunner {
    pub fn new(
        descriptor: RunnerDescriptor,
        handler: impl FnMut(RunnerContext, Task) -> RuntimeResult<RunnerResult> + Send + 'static,
    ) -> Self {
        Self::with_handler(descriptor, NativeHandler::Owned(Box::new(handler)))
    }

    /// Creates a builtin runner whose entry handler borrows typed local tasks.
    ///
    /// This is the allocation-free in-process path. Wire-backed payloads are
    /// still decoded to an owned temporary by `BatchPayload::task_at`.
    pub fn new_borrowed(
        descriptor: RunnerDescriptor,
        handler: impl FnMut(&RunnerContext, &Task) -> RuntimeResult<RunnerResult> + Send + 'static,
    ) -> Self {
        Self::with_handler(descriptor, NativeHandler::Borrowed(Box::new(handler)))
    }

    pub fn new_cancellable(
        descriptor: RunnerDescriptor,
        handler: impl FnMut(RunnerContext, Task, CancellationProbe) -> RuntimeResult<RunnerResult>
        + Send
        + 'static,
    ) -> Self {
        Self::with_handler(
            descriptor,
            NativeHandler::CancellableOwned(Box::new(handler)),
        )
    }

    pub fn new_borrowed_cancellable(
        descriptor: RunnerDescriptor,
        handler: impl FnMut(&RunnerContext, &Task, &CancellationProbe) -> RuntimeResult<RunnerResult>
        + Send
        + 'static,
    ) -> Self {
        Self::with_handler(
            descriptor,
            NativeHandler::CancellableBorrowed(Box::new(handler)),
        )
    }

    fn with_handler(descriptor: RunnerDescriptor, handler: NativeHandler) -> Self {
        Self {
            descriptor,
            handler,
            cancellations: Arc::new(NativeCancellationRegistry::default()),
        }
    }
}

struct NativeInvocationGuard(Arc<NativeCancellationRegistry>);

impl Drop for NativeInvocationGuard {
    fn drop(&mut self) {
        self.0.finish();
    }
}

impl Runner for NativeRunner {
    fn descriptor(&self) -> &RunnerDescriptor {
        &self.descriptor
    }

    fn run_batch(
        &mut self,
        ctx: RunnerContext,
        batch: WorkBatch,
    ) -> RuntimeResult<CompletionBatch> {
        let cancellation = self.cancellations.begin(&ctx.invocation_id, &batch.entries);
        let _invocation_guard = NativeInvocationGuard(self.cancellations.clone());
        let mut results = Vec::with_capacity(batch.entries.len());
        for (index, entry) in batch.entries.iter().enumerate() {
            cancellation.current.store(index, Ordering::Release);
            let probe = CancellationProbe {
                batch: cancellation.clone(),
                entry: index,
            };
            if probe.is_cancelled() {
                results.push(cancelled_entry(entry));
                continue;
            }
            let task = match batch.payload_task(entry.payload_index) {
                Ok(task) if task.task_id == entry.task_id => task,
                Ok(_) => {
                    results.push(EntryCompletion {
                        entry_id: entry.entry_id.clone(),
                        task_id: entry.task_id.clone(),
                        result: None,
                        error: Some(mutsuki_runtime_contracts::RuntimeError::new(
                            mutsuki_runtime_contracts::ERR_TASK_CLAIM_CONFLICT,
                            "native_runner",
                            format!("batch.entry.{}.payload_task_id", entry.entry_id),
                        )),
                    });
                    continue;
                }
                Err(error) => {
                    results.push(EntryCompletion {
                        entry_id: entry.entry_id.clone(),
                        task_id: entry.task_id.clone(),
                        result: None,
                        error: Some(error),
                    });
                    continue;
                }
            };
            if probe.is_cancelled() {
                results.push(cancelled_entry(entry));
                continue;
            }
            let result = match &mut self.handler {
                NativeHandler::Owned(handler) => handler(ctx.clone(), task.into_owned()),
                NativeHandler::Borrowed(handler) => handler(&ctx, task.as_ref()),
                NativeHandler::CancellableOwned(handler) => {
                    handler(ctx.clone(), task.into_owned(), probe)
                }
                NativeHandler::CancellableBorrowed(handler) => handler(&ctx, task.as_ref(), &probe),
            };
            match result {
                Ok(result) => results.push(EntryCompletion {
                    entry_id: entry.entry_id.clone(),
                    task_id: entry.task_id.clone(),
                    result: Some(result),
                    error: None,
                }),
                Err(failure) => results.push(EntryCompletion {
                    entry_id: entry.entry_id.clone(),
                    task_id: entry.task_id.clone(),
                    result: None,
                    error: Some(failure.error().clone()),
                }),
            }
        }
        Ok(CompletionBatch::from_results(&batch, results))
    }

    fn cancel(&mut self, invocation_id: &str) -> RuntimeResult<()> {
        self.cancellations.request(invocation_id);
        Ok(())
    }

    fn dispose(&mut self) -> RuntimeResult<()> {
        self.cancellations.clear();
        Ok(())
    }

    fn management_handle(&self) -> Option<Arc<dyn RunnerManagementHandle>> {
        Some(self.cancellations.clone())
    }
}

fn cancelled_entry(entry: &mutsuki_runtime_contracts::BatchEntry) -> EntryCompletion {
    let mut result = RunnerResult::completed(entry.task_id.clone());
    result.status = RunnerStatus::Cancelled;
    EntryCompletion {
        entry_id: entry.entry_id.clone(),
        task_id: entry.task_id.clone(),
        result: Some(result),
        error: None,
    }
}
