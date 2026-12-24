//! Cancelling one task must not reach the other tasks that share a batch with it.

use std::collections::BTreeSet;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use mutsuki_runtime_contracts::*;
use mutsuki_runtime_core::{RuntimeFailure, RuntimeResult};
use mutsuki_runtime_sdk::{AsyncRunnerContext, HostControl, SdkProtocol, TaskAwaitRunnerAdapter};
use serde_json::{Value, json};

use super::helpers::*;
use crate::*;

const WAIT: Duration = Duration::from_secs(10);

struct ToolWork;
impl SdkProtocol for ToolWork {
    const PROTOCOL_ID: &'static str = "tool.work";
}

struct SubTurn;
impl SdkProtocol for SubTurn {
    const PROTOCOL_ID: &'static str = "sub.run";
}

/// Holds work named by its session until the test lets go of it.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    entered: BTreeSet<String>,
    opened: BTreeSet<String>,
}

impl Gate {
    fn pass(&self, name: &str) {
        let mut state = self.state.lock().unwrap();
        state.entered.insert(name.into());
        self.changed.notify_all();
        let (_state, timeout) = self
            .changed
            .wait_timeout_while(state, WAIT, |state| !state.opened.contains(name))
            .unwrap();
        assert!(!timeout.timed_out(), "`{name}` was never let go");
    }

    fn wait_for(&self, name: &str) {
        let state = self.state.lock().unwrap();
        let (_state, timeout) = self
            .changed
            .wait_timeout_while(state, WAIT, |state| !state.entered.contains(name))
            .unwrap();
        assert!(!timeout.timed_out(), "`{name}` never started");
    }

    fn open(&self, name: &str) {
        self.state.lock().unwrap().opened.insert(name.into());
        self.changed.notify_all();
    }
}

type Sessions = Arc<Mutex<BTreeSet<String>>>;

/// Held by the future of a turn, as an agent loop holds its session.
struct SessionLease(Sessions, String);

impl Drop for SessionLease {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

struct Turns {
    runtime: HostRuntime,
    turn_gate: Arc<Gate>,
    tool_gate: Arc<Gate>,
    sessions: Sessions,
    tools_run: Arc<Mutex<Vec<String>>>,
}

/// A turn takes its session, passes the turn gate on its first poll if asked to, calls the
/// sub-turns in `subs`, a tool without cascade in `detached`, and one tool per name in `tools`.
async fn turn(
    ctx: AsyncRunnerContext,
    task: Task,
    gate: Arc<Gate>,
    held: Sessions,
) -> RuntimeResult<RunnerResult> {
    let fail = |code: &str| {
        let error = RuntimeError::new(code, "test.turn", task.task_id.to_string());
        Err(RuntimeFailure::new(error))
    };
    let input = Value::from(task.payload.clone());
    let list = |name: &str| input[name].as_array().cloned().unwrap_or_default();
    let session = input["session"].as_str().unwrap().to_string();
    if !held.lock().unwrap().insert(session.clone()) {
        return fail("test.session.busy");
    }
    let _lease = SessionLease(held, session);
    if input["gated"] == true {
        gate.pass(task.task_id.as_str());
    }
    let mut outcomes = Vec::new();
    if !list("subs").is_empty() {
        let subs = ctx.call_batch::<SubTurn, _>(list("subs")).await?;
        outcomes.extend(subs.into_iter().map(Into::into));
    }
    if input["detached"].is_string() {
        let call =
            ctx.call_with_cancel_policy::<ToolWork>(&input["detached"], CancelPolicy::Detach);
        outcomes.push(call.await?.into());
    }
    let tools = ctx.call_batch::<ToolWork, _>(list("tools")).await?;
    outcomes.extend(tools.into_iter().map(Into::into));
    if outcomes
        .iter()
        .any(|outcome| !matches!(outcome, TaskOutcome::Completed { .. }))
    {
        return fail("test.call.lost");
    }
    Ok(RunnerResult::completed(task.task_id))
}

fn turns() -> Turns {
    turns_with(|_| {})
}

/// Turns, sub-turns and gated tools. Every runner works on whole batches.
fn turns_with(configure: impl FnOnce(&mut HostRuntimeConfig)) -> Turns {
    let turn_gate = Arc::new(Gate::default());
    let tool_gate = Arc::new(Gate::default());
    let sessions = Sessions::default();
    let tools_run = Arc::new(Mutex::new(Vec::new()));

    let mut outer = descriptor("turn.runner", "turn.run");
    let mut sub = descriptor("sub.runner", "sub.run");
    let mut tool = descriptor_with_class("tool.runner", "tool.work", ExecutionClass::Blocking);
    for descriptor in [&mut outer, &mut sub, &mut tool] {
        descriptor.batch.max_batch_entries = 32;
    }
    for descriptor in [&mut outer, &mut sub] {
        descriptor.contract_surfaces.extend([
            "requires:task_protocol:tool.work".into(),
            "requires:task_protocol:sub.run".into(),
        ]);
    }

    let client = Arc::new(DeferredHostClient::new("test.cancellation"));
    let mut host = RuntimeBootstrapper::new();
    host.register_manifest(runner_manifest(
        "plugin-a",
        vec![outer.clone(), sub.clone(), tool.clone()],
    ));
    for descriptor in [outer, sub] {
        let (gate, held) = (turn_gate.clone(), sessions.clone());
        host.register_runner(Box::new(TaskAwaitRunnerAdapter::new(
            descriptor,
            client.clone(),
            Box::new(move |ctx, task| Box::pin(turn(ctx, task, gate.clone(), held.clone()))),
        )));
    }
    let (gate, run) = (tool_gate.clone(), tools_run.clone());
    host.register_runner(Box::new(NativeRunner::new(tool, move |_ctx, task| {
        let name = Value::from(task.payload.clone())
            .as_str()
            .unwrap()
            .to_string();
        run.lock().unwrap().push(name.clone());
        gate.pass(&name);
        Ok(RunnerResult::completed(task.task_id))
    })));
    let mut config = HostRuntimeConfig {
        event_driven: true,
        ..HostRuntimeConfig::default()
    };
    configure(&mut config);
    let runtime = host
        .into_host_runtime_with_config(runtime_profile(), config)
        .unwrap();
    client.bind(runtime.host_context()).unwrap();
    Turns {
        runtime,
        turn_gate,
        tool_gate,
        sessions,
        tools_run,
    }
}

impl Turns {
    fn submit(&self, id: &str, session: &str, gated: bool, tools: &[&str]) -> TaskHandle {
        self.submit_input(
            id,
            json!({"session": session, "gated": gated, "tools": tools}),
        )
    }

    fn submit_input(&self, id: &str, input: Value) -> TaskHandle {
        self.runtime
            .submit_task(Task::new(id, "turn.run", input))
            .unwrap()
    }

    fn error(&self, handle: &TaskHandle) -> Option<RuntimeError> {
        let outcome = self
            .runtime
            .wait_task_states(vec![handle.clone()], WAIT)
            .unwrap()
            .remove(0)
            .outcome;
        match outcome {
            Some(TaskOutcome::Failed { error, .. }) => Some(error),
            _ => None,
        }
    }

    fn cancel(&self, handle: &TaskHandle) {
        HostControl::cancel_task(&self.runtime, handle).unwrap();
    }

    fn end_status(&self, handle: &TaskHandle) -> Option<TaskStatus> {
        self.runtime
            .wait_task_states(vec![handle.clone()], WAIT)
            .unwrap()
            .remove(0)
            .status
    }

    fn wait_for_status(&self, task_id: &str, expected: TaskStatus) {
        let started = std::time::Instant::now();
        while self.runtime.task_status(task_id) != Some(expected.clone()) {
            assert!(started.elapsed() < WAIT, "{task_id} never {expected:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Two turns in one running batch, stopped in the first poll of `turn-a`.
    fn two_turns_in_one_batch(&self) -> (TaskHandle, TaskHandle) {
        let before = self.submit("before", "other", true, &[]);
        self.turn_gate.wait_for("before");
        let first = self.submit("turn-a", "session-a", true, &["tool-a"]);
        let second = self.submit("turn-b", "session-b", true, &["tool-b"]);
        self.turn_gate.open("before");
        assert_eq!(self.end_status(&before), Some(TaskStatus::Completed));
        self.turn_gate.wait_for("turn-a");
        assert_eq!(
            self.runtime.task_status("turn-b"),
            Some(TaskStatus::Running)
        );
        (first, second)
    }
}

#[test]
fn cancelled_turn_leaves_the_other_turn_of_its_batch_running() {
    // The adapter used to remember only the last entry of a batch, so try both.
    for cancel_first in [true, false] {
        let turns = turns();
        turns.tool_gate.open("tool-a");
        turns.tool_gate.open("tool-b");
        let (first, second) = turns.two_turns_in_one_batch();
        let (cancelled, other, session) = if cancel_first {
            (&first, &second, "session-a")
        } else {
            (&second, &first, "session-b")
        };
        turns.cancel(cancelled);
        turns.turn_gate.open("turn-a");
        turns.turn_gate.open("turn-b");

        assert_eq!(turns.end_status(cancelled), Some(TaskStatus::Cancelled));
        assert_eq!(turns.end_status(other), Some(TaskStatus::Completed));
        let next = turns.submit("next", session, false, &[]);
        assert_eq!(turns.end_status(&next), Some(TaskStatus::Completed));
        assert!(turns.sessions.lock().unwrap().is_empty());
    }
}

#[test]
fn cancelling_every_entry_of_a_batch_frees_every_future() {
    let turns = turns();
    let (first, second) = turns.two_turns_in_one_batch();
    turns.cancel(&first);
    turns.cancel(&second);
    turns.turn_gate.open("turn-a");
    turns.turn_gate.open("turn-b");

    assert_eq!(turns.end_status(&first), Some(TaskStatus::Cancelled));
    assert_eq!(turns.end_status(&second), Some(TaskStatus::Cancelled));
    assert!(turns.sessions.lock().unwrap().is_empty());
}

#[test]
fn cancelled_turn_takes_only_its_own_tool_calls_out_of_a_shared_batch() {
    let turns = turns();
    let blocker = turns.submit("blocker", "other", false, &["slow"]);
    turns.tool_gate.wait_for("slow");
    let mut handles = Vec::new();
    for (id, tools) in [
        ("turn-a", ["a1", "a2", "a3"].as_slice()),
        ("turn-b", ["b1"].as_slice()),
    ] {
        handles.push(turns.submit(id, id, false, tools));
        turns.wait_for_status(id, TaskStatus::Waiting);
    }
    turns.tool_gate.open("slow");
    turns.tool_gate.wait_for("a1");
    assert_eq!(turns.end_status(&blocker), Some(TaskStatus::Completed));
    turns.wait_for_status("turn-b:call:1", TaskStatus::Running);

    turns.cancel(&handles[0]);
    assert_eq!(turns.end_status(&handles[0]), Some(TaskStatus::Cancelled));
    assert!(!turns.sessions.lock().unwrap().contains("turn-a"));
    for name in ["a1", "a2", "a3", "b1"] {
        turns.tool_gate.open(name);
    }

    assert_eq!(turns.end_status(&handles[1]), Some(TaskStatus::Completed));
    for call in 1..=3 {
        turns.wait_for_status(&format!("turn-a:call:{call}"), TaskStatus::Cancelled);
    }
    // The call that had begun runs to its end; the two still queued behind it never start.
    assert_eq!(*turns.tools_run.lock().unwrap(), ["slow", "a1", "b1"]);
}

#[test]
fn deadline_frees_the_sessions_of_sub_turns() {
    let by_clock = RunnerLimits {
        wall_clock_deadline: Some(Duration::from_millis(500)),
        ..RunnerLimits::default()
    };
    let by_tick = RunnerLimits {
        deadline_ticks: Some(40),
        ..RunnerLimits::default()
    };
    for limits in [by_clock, by_tick] {
        let turns = turns_with(|config| {
            config.runner_limits.insert("turn.runner".into(), limits);
        });
        let outer = turns.submit_input(
            "outer",
            json!({"session": "outer", "gated": true, "subs": [
                {"session": "s1"},
                {"session": "s2", "tools": ["t2"]},
            ]}),
        );
        turns.turn_gate.wait_for("outer");
        let _before = turns.submit("before", "before", true, &[]);
        turns.turn_gate.open("outer");
        turns.turn_gate.wait_for("before");
        turns.tool_gate.wait_for("t2");
        turns.wait_for_status("outer:call:1", TaskStatus::Completed);
        // The outer turn looks at its first sub-turn in one batch with a turn that is stuck.
        let stuck = turns.submit("stuck", "stuck", true, &[]);
        turns.turn_gate.open("before");
        turns.turn_gate.wait_for("stuck");
        assert_eq!(
            turns.runtime.task_status("outer"),
            Some(TaskStatus::Running)
        );

        turns.wait_for_status("outer:call:2", TaskStatus::Cancelled);
        assert!(!turns.sessions.lock().unwrap().contains("s2"));
        turns.turn_gate.open("stuck");
        turns.tool_gate.open("t2");
        assert_eq!(turns.end_status(&outer), Some(TaskStatus::Cancelled));
        assert_eq!(turns.end_status(&stuck), Some(TaskStatus::Cancelled));
    }
}

#[test]
fn call_that_ignores_its_cancel_does_not_hold_up_the_calls_of_others() {
    let turns = turns_with(|config| config.cancel_grace_period = Some(Duration::from_millis(100)));
    let blocker = turns.submit("blocker", "other", false, &["slow"]);
    turns.tool_gate.wait_for("slow");
    let first = turns.submit("turn-a", "a", false, &["a1"]);
    turns.wait_for_status("turn-a", TaskStatus::Waiting);
    let second = turns.submit("turn-b", "b", false, &["b1"]);
    turns.wait_for_status("turn-b", TaskStatus::Waiting);
    turns.tool_gate.open("slow");
    turns.tool_gate.wait_for("a1");
    assert_eq!(turns.end_status(&blocker), Some(TaskStatus::Completed));

    turns.cancel(&first);

    // The other turn hears of it while the cancelled call is still stuck.
    assert_eq!(turns.error(&second).unwrap().code, "test.call.lost");
    let call = TaskHandle {
        task_id: "turn-b:call:1".into(),
        protocol_id: "tool.work".into(),
        ..second
    };
    assert_eq!(
        turns.error(&call).unwrap().route,
        "host.runner.batch_interrupted"
    );
    assert_eq!(
        turns.runtime.task_status("turn-a:call:1"),
        Some(TaskStatus::Running)
    );
    turns.tool_gate.open("a1");
    turns.wait_for_status("turn-a:call:1", TaskStatus::Cancelled);
    assert_eq!(*turns.tools_run.lock().unwrap(), ["slow", "a1"]);
}

#[test]
fn call_cancelled_before_it_began_does_not_cut_a_long_one_short() {
    let grace = Duration::from_millis(50);
    let turns = turns_with(|config| config.cancel_grace_period = Some(grace));
    let _blocker = turns.submit("blocker", "other", false, &["slow"]);
    turns.tool_gate.wait_for("slow");
    let long = turns.submit("turn-a", "a", false, &["long"]);
    turns.wait_for_status("turn-a", TaskStatus::Waiting);
    let waiting = turns.submit("turn-b", "b", false, &["b1"]);
    turns.wait_for_status("turn-b", TaskStatus::Waiting);
    turns.tool_gate.open("slow");
    turns.tool_gate.wait_for("long");

    turns.cancel(&waiting);
    std::thread::sleep(grace * 6);
    turns.tool_gate.open("long");

    assert_eq!(turns.end_status(&long), Some(TaskStatus::Completed));
    turns.wait_for_status("turn-b:call:1", TaskStatus::Cancelled);
}

#[test]
fn child_that_cannot_be_cancelled_does_not_save_its_siblings() {
    let turns = turns();
    let outer = turns.submit_input(
        "outer",
        json!({"session": "outer", "subs": [
            {"session": "s1", "detached": "t1"},
            {"session": "s2", "tools": ["t2"]},
        ]}),
    );
    for id in ["outer", "outer:call:1", "outer:call:2"] {
        turns.wait_for_status(id, TaskStatus::Waiting);
    }

    let error = HostControl::cancel_task(&turns.runtime, &outer).unwrap_err();

    assert_eq!(error.error().code, ERR_TASK_CANCEL_POLICY_UNSUPPORTED);
    turns.wait_for_status("outer:call:2", TaskStatus::Cancelled);
    assert_eq!(
        *turns.sessions.lock().unwrap(),
        BTreeSet::from(["s1".to_string()])
    );
    turns.tool_gate.open("t1");
    turns.tool_gate.open("t2");
}

#[test]
fn cancelling_thousands_of_running_calls_is_quick() {
    const CALLS: usize = 4000;
    let mut parent = descriptor("parent.runner", "parent.work");
    parent
        .contract_surfaces
        .push("requires:task_protocol:tool.work".into());
    let mut tool = descriptor_with_class("tool.runner", "tool.work", ExecutionClass::Blocking);
    tool.batch.max_batch_entries = CALLS;
    let gate = Arc::new(Gate::default());
    let client = Arc::new(DeferredHostClient::new("test.cancellation"));
    let mut host = RuntimeBootstrapper::new();
    host.register_manifest(runner_manifest(
        "plugin-a",
        vec![parent.clone(), tool.clone()],
    ));
    host.register_runner(Box::new(TaskAwaitRunnerAdapter::new(
        parent,
        client.clone(),
        Box::new(|ctx, task| {
            Box::pin(async move {
                ctx.call_batch::<ToolWork, _>(0..CALLS).await?;
                Ok(RunnerResult::completed(task.task_id))
            })
        }),
    )));
    let held = gate.clone();
    host.register_runner(Box::new(NativeRunner::new(tool, move |_ctx, task| {
        held.pass("first");
        Ok(RunnerResult::completed(task.task_id))
    })));
    let mut config = HostRuntimeConfig {
        event_driven: true,
        ..HostRuntimeConfig::default()
    };
    config.runner_limits.insert(
        "tool.runner".into(),
        RunnerLimits {
            max_inflight: CALLS,
            ..RunnerLimits::default()
        },
    );
    let runtime = host
        .into_host_runtime_with_config(runtime_profile(), config)
        .unwrap();
    client.bind(runtime.host_context()).unwrap();
    let parent = runtime
        .submit_task(Task::new("parent", "parent.work", json!({})))
        .unwrap();
    gate.wait_for("first");

    let running = runtime.statistics().unwrap().tasks.running;
    assert!(running >= CALLS, "only {running} calls run");
    let started = std::time::Instant::now();
    HostControl::cancel_task(&runtime, &parent).unwrap();
    let elapsed = started.elapsed();
    gate.open("first");

    // One look at each running entry per call took 8 s.
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
}

#[test]
fn turn_goes_on_at_once_when_its_call_is_cancelled() {
    let turns = turns();
    let blocker = turns.submit("blocker", "other", false, &["slow"]);
    turns.tool_gate.wait_for("slow");
    let turn = turns.submit("turn", "session", false, &["queued"]);
    turns.wait_for_status("turn", TaskStatus::Waiting);
    turns.cancel(&TaskHandle {
        task_id: "turn:call:1".into(),
        protocol_id: "tool.work".into(),
        ..turn.clone()
    });
    assert_eq!(turns.error(&turn).unwrap().code, "test.call.lost");
    turns.tool_gate.open("slow");
    assert_eq!(turns.end_status(&blocker), Some(TaskStatus::Completed));
}

#[test]
fn work_of_a_runner_that_does_not_come_back_fails_at_once() {
    let turns = turns_with(|config| config.cancel_grace_period = Some(Duration::from_millis(100)));
    let stuck = turns.submit("stuck", "a", false, &["held"]);
    turns.tool_gate.wait_for("held");
    let queued = turns.submit("queued", "b", false, &["b1"]);
    turns.wait_for_status("queued", TaskStatus::Waiting);
    let call_error = |turn: &str| {
        let call = TaskHandle {
            task_id: format!("{turn}:call:1").into(),
            protocol_id: "tool.work".into(),
            ..stuck.clone()
        };
        turns.error(&call).unwrap()
    };

    turns.cancel(&stuck);

    // The call in the queue and one made later both end while the runner is still stuck.
    assert_eq!(turns.error(&queued).unwrap().code, "test.call.lost");
    assert_eq!(call_error("queued").route, "host.runner.isolated");
    let later = turns.submit("later", "c", false, &["c1"]);
    assert_eq!(turns.error(&later).unwrap().code, "test.call.lost");
    assert_eq!(call_error("later").route, "host.runner.isolated");
    // Its return changes nothing, and turns without that tool never noticed.
    turns.tool_gate.open("held");
    turns.wait_for_status("stuck:call:1", TaskStatus::Cancelled);
    let after = turns.submit("after", "d", false, &["d1"]);
    assert_eq!(turns.error(&after).unwrap().code, "test.call.lost");
    let plain = turns.submit("plain", "e", false, &[]);
    assert_eq!(turns.end_status(&plain), Some(TaskStatus::Completed));
    assert_eq!(*turns.tools_run.lock().unwrap(), ["held"]);
}

#[test]
fn suspended_turn_fails_when_its_runner_does_not_come_back() {
    let turns = turns_with(|config| config.cancel_grace_period = Some(Duration::from_millis(100)));
    let suspended = turns.submit("suspended", "a", false, &["held"]);
    turns.tool_gate.wait_for("held");
    let stuck = turns.submit("stuck", "b", true, &[]);
    turns.turn_gate.wait_for("stuck");
    let queued = turns.submit("queued", "c", false, &[]);

    turns.cancel(&stuck);

    assert_eq!(turns.error(&queued).unwrap().route, "host.runner.isolated");
    turns.tool_gate.open("held");
    assert_eq!(
        turns.error(&suspended).unwrap().route,
        "host.runner.isolated"
    );
    turns.turn_gate.open("stuck");
    assert_eq!(turns.end_status(&stuck), Some(TaskStatus::Cancelled));
}

#[test]
fn turn_goes_on_at_once_when_its_cancelled_sub_turn_has_a_child_that_refuses() {
    let turns = turns();
    let outer = turns.submit_input(
        "outer",
        json!({"session": "outer", "subs": [
            {"session": "s1", "subs": [{"session": "s2", "detached": "t1"}]},
        ]}),
    );
    turns.wait_for_status("outer:call:1:call:1", TaskStatus::Waiting);
    let sub = TaskHandle {
        task_id: "outer:call:1".into(),
        protocol_id: "sub.run".into(),
        ..outer.clone()
    };

    let error = HostControl::cancel_task(&turns.runtime, &sub).unwrap_err();

    assert_eq!(error.error().code, ERR_TASK_CANCEL_POLICY_UNSUPPORTED);
    assert_eq!(turns.error(&outer).unwrap().code, "test.call.lost");
    turns.tool_gate.open("t1");
}

#[test]
fn batch_ends_although_the_history_dropped_one_of_its_tasks() {
    let mut tool = descriptor_with_class("tool.runner", "tool.work", ExecutionClass::Blocking);
    tool.batch.max_batch_entries = 8;
    let gate = Arc::new(Gate::default());
    let mut host = RuntimeBootstrapper::new();
    host.register_manifest(runner_manifest("plugin-a", vec![tool.clone()]));
    let held = gate.clone();
    host.register_runner(Box::new(NativeRunner::new(tool, move |_ctx, task| {
        if matches!(task.task_id.as_str(), "before" | "e1") {
            held.pass(task.task_id.as_str());
        }
        Ok(RunnerResult::completed(task.task_id))
    })));
    let config = HostRuntimeConfig {
        event_driven: true,
        cancel_grace_period: Some(Duration::from_millis(50)),
        task_history_retention: Some(mutsuki_runtime_core::TaskHistoryRetention::new(1, 1)),
        ..HostRuntimeConfig::default()
    };
    let runtime = host
        .into_host_runtime_with_config(runtime_profile(), config)
        .unwrap();
    let submit = |id: &str| {
        runtime
            .submit_task(Task::new(id, "tool.work", json!({})))
            .unwrap()
    };
    submit("before");
    gate.wait_for("before");
    let entries = ["e0", "e1", "e2"].map(submit);
    gate.open("before");
    gate.wait_for("e1");

    HostControl::cancel_task(&runtime, &entries[1]).unwrap();
    runtime
        .wait_task_states(vec![entries[2].clone()], WAIT)
        .unwrap();
    assert_eq!(runtime.task_status("e0"), None);
    gate.open("e1");

    let states = runtime.wait_task_states(vec![entries[1].clone()], WAIT);
    let status = states.unwrap().remove(0).status;
    assert!(
        matches!(status, None | Some(TaskStatus::Cancelled)),
        "{status:?}"
    );
}
