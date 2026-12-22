//! Per-run steer input queue and `RuntimeHandle::steer_run` lifecycle.
//!
//! These tests drive the public runtime handle and a real Lua app kept active
//! behind a gated scripted provider. They assert ordering, bounded capacity,
//! ownership checks, rejection codes and terminal cleanup without relying on
//! the later Lua `freya.run` SDK.

mod common;

use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    AppInstanceId, CallContext, Cancellation, HostValue, LuaPackage, PackageSource, RealmLimits,
    RunHandle, RunId, RunInput, RunInputSequence, RunProtocolVersion, RunSteerRequest, Runtime,
    RuntimeError, RuntimeErrorCode, ValueLimits,
};
use purr_kit::inference::Provider;

use common::block_on;

const RUN_APP_SOURCE: &str = r#"
freya.app.command("run", function(input)
    local reply = freya.llm.generate({
        prompt = input.prompt,
        model = "scripted/model"
    })
    return { text = reply.text }
end)
freya.app.command("fail", function()
    error("intentional failure")
end)
freya.app.command("ready", function()
    return { ready = true }
end)
"#;

const OTHER_APP_SOURCE: &str = r#"
freya.app.command("ready", function()
    return { ready = true }
end)
"#;

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{label}: {error}"),
    }
}

fn expect_err<T>(result: Result<T, RuntimeError>, label: &str) -> RuntimeError {
    match result {
        Ok(_) => panic!("{label}: expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn expect_input(result: Result<Option<RunInput>, RuntimeError>, label: &str) -> RunInput {
    match expect_ok(result, label) {
        Some(input) => input,
        None => panic!("{label}: expected a queued input"),
    }
}

fn gated_runtime(capacity: Option<usize>) -> (Runtime, ScriptedGate, Receiver<()>) {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator
            .with_gate(gate.clone())
            .with_entry_signal(entered_tx),
        Err(error) => panic!("the scripted generator could not be built: {error}"),
    };
    let provider = Provider::new(Arc::new(generator));
    let runtime = match capacity {
        Some(capacity) => expect_ok(
            Runtime::with_run_input_capacity(provider, capacity),
            "Runtime::with_run_input_capacity",
        ),
        None => Runtime::new(provider),
    };
    (runtime, gate, entered_rx)
}

fn start_run_app(runtime: &Runtime) -> AppInstanceId {
    let app = LuaPackage::new("lua.run.steer", "1.0.0").with_source(PackageSource::inline(
        RUN_APP_SOURCE,
        "@lua.run.steer/init.lua",
    ));
    expect_ok(block_on(runtime.start_app(app, Vec::new())), "start_app")
}

fn start_other_app(runtime: &Runtime) -> AppInstanceId {
    let app = LuaPackage::new("lua.run.other", "1.0.0").with_source(PackageSource::inline(
        OTHER_APP_SOURCE,
        "@lua.run.other/init.lua",
    ));
    expect_ok(block_on(runtime.start_app(app, Vec::new())), "start_app")
}

fn start_gated_run(
    runtime: &Runtime,
    instance: &AppInstanceId,
    entered: &Receiver<()>,
) -> RunHandle {
    let input = HostValue::map([("prompt".to_owned(), HostValue::String("go".to_owned()))]);
    let handle = expect_ok(runtime.start_run(instance, "run", input), "start_run");
    match entered.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the scripted provider was never entered"),
        Err(RecvTimeoutError::Disconnected) => panic!("the provider entry signal disconnected"),
    }
    handle
}

fn steer(runtime: &Runtime, run_id: &RunId, input: HostValue) -> RunInputSequence {
    let request = RunSteerRequest::new(run_id.clone(), input);
    let receipt = expect_ok(runtime.steer_run(request), "steer_run");
    assert_eq!(receipt.protocol_version(), RunProtocolVersion::V1);
    assert_eq!(receipt.run_id(), run_id);
    receipt.sequence()
}

fn next_sequence(sequence: RunInputSequence) -> RunInputSequence {
    match sequence.next() {
        Some(next) => next,
        None => panic!("the test sequence space was unexpectedly exhausted"),
    }
}

fn matching_context(runtime: &Runtime, instance: &AppInstanceId, run: &RunId) -> CallContext {
    let app = common::expect_ok(
        runtime
            .app_runtime(instance)
            .ok_or("the app instance has no active Lua runtime"),
    );
    let plugin = app.plugin_id().as_str().to_owned();
    CallContext::new()
        .with_app("lua.run.steer")
        .with_instance(instance.as_str())
        .with_run(run.as_str())
        .with_plugin(plugin)
}

#[test]
fn steering_queues_ordered_inputs_for_fifo_dequeue_and_completion_rejects_later_steers() {
    let (runtime, gate, entered) = gated_runtime(None);
    let instance = start_run_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let first_sequence = steer(
        &runtime,
        &run_id,
        HostValue::String("focus on tests".to_owned()),
    );
    let second_sequence = steer(&runtime, &run_id, HostValue::Integer(2));
    assert_eq!(first_sequence, RunInputSequence::FIRST);
    assert_eq!(next_sequence(first_sequence), second_sequence);
    assert!(second_sequence > first_sequence);

    let first = expect_input(
        runtime.take_run_input(&instance, &run_id),
        "first take_run_input",
    );
    assert_eq!(first.run_id(), &run_id);
    assert_eq!(first.sequence(), first_sequence);
    assert_eq!(
        first.input(),
        &HostValue::String("focus on tests".to_owned())
    );
    let second = expect_input(
        runtime.take_run_input(&instance, &run_id),
        "second take_run_input",
    );
    assert_eq!(second.sequence(), second_sequence);
    assert_eq!(second.input(), &HostValue::Integer(2));

    let empty = expect_ok(
        runtime.take_run_input(&instance, &run_id),
        "empty take_run_input",
    );
    assert!(
        empty.is_none(),
        "an active run with no pending input returns None"
    );

    let late_sequence = steer(&runtime, &run_id, HostValue::String("late".to_owned()));
    assert_eq!(late_sequence, next_sequence(second_sequence));
    let pending = expect_input(
        runtime.take_run_input(&instance, &run_id),
        "pending take_run_input",
    );
    assert_eq!(pending.sequence(), late_sequence);

    gate.open();
    let outcome = expect_ok(block_on(handle.wait()), "waiting for the active run");
    assert_eq!(outcome.run(), &run_id);
    assert_eq!(outcome.instance(), &instance);
    assert_eq!(
        outcome.value().get("text"),
        Some(&HostValue::String("answer".to_owned()))
    );
    assert!(!runtime.is_run_active(&run_id));

    let error = expect_err(
        runtime.steer_run(RunSteerRequest::new(
            run_id.clone(),
            HostValue::String("after completion".to_owned()),
        )),
        "steer after completion",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    let error = expect_err(
        runtime.take_run_input(&instance, &run_id),
        "take after completion",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn context_dequeue_enforces_instance_run_and_plugin_ownership() {
    let (runtime, gate, entered) = gated_runtime(None);
    let instance = start_run_app(&runtime);
    let other_instance = start_other_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();
    let plugin = matching_context(&runtime, &instance, &run_id)
        .plugin_id()
        .map(str::to_owned)
        .unwrap_or_else(|| panic!("the matching context carries a plugin"));

    assert_eq!(
        steer(&runtime, &run_id, HostValue::String("first".to_owned())),
        RunInputSequence::FIRST
    );
    let second_sequence = steer(&runtime, &run_id, HostValue::Integer(2));

    let wrong_plugin =
        matching_context(&runtime, &instance, &run_id).with_plugin("lua.foreign.plugin");
    let error = expect_err(
        runtime.take_run_input_for_context(&wrong_plugin),
        "context with a foreign plugin",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    let wrong_instance =
        matching_context(&runtime, &instance, &run_id).with_instance(other_instance.as_str());
    let error = expect_err(
        runtime.take_run_input_for_context(&wrong_instance),
        "context with a foreign instance",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    let missing_run = CallContext::new()
        .with_instance(instance.as_str())
        .with_plugin(plugin.as_str());
    let error = expect_err(
        runtime.take_run_input_for_context(&missing_run),
        "context without a run identity",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    let missing_instance = CallContext::new()
        .with_run(run_id.as_str())
        .with_plugin(plugin.as_str());
    let error = expect_err(
        runtime.take_run_input_for_context(&missing_instance),
        "context without an instance identity",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    let missing_plugin = CallContext::new()
        .with_instance(instance.as_str())
        .with_run(run_id.as_str());
    let error = expect_err(
        runtime.take_run_input_for_context(&missing_plugin),
        "context without a plugin identity",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled = matching_context(&runtime, &instance, &run_id).with_cancellation(cancellation);
    let error = expect_err(
        runtime.take_run_input_for_context(&cancelled),
        "cancelled caller context",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    let error = expect_err(
        runtime.take_run_input(&other_instance, &run_id),
        "take through a foreign live instance",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    let context = matching_context(&runtime, &instance, &run_id);
    let first = expect_input(
        runtime.take_run_input_for_context(&context),
        "matching context dequeue",
    );
    assert_eq!(first.sequence(), RunInputSequence::FIRST);
    assert_eq!(first.input(), &HostValue::String("first".to_owned()));

    let second = expect_input(
        runtime.take_run_input(&instance, &run_id),
        "remaining instance dequeue",
    );
    assert_eq!(second.sequence(), second_sequence);
    assert_eq!(second.input(), &HostValue::Integer(2));

    let empty = expect_ok(
        runtime.take_run_input_for_context(&context),
        "empty matching context dequeue",
    );
    assert!(empty.is_none());

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the gated run");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop first app");
    expect_ok(
        block_on(runtime.stop_app(&other_instance)),
        "stop second app",
    );
}

#[test]
fn full_queue_rejects_fast_without_consuming_sequences_and_zero_capacity_is_invalid() {
    let (runtime, gate, entered) = gated_runtime(Some(2));
    let instance = start_run_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let first = steer(&runtime, &run_id, HostValue::Integer(1));
    let second = steer(&runtime, &run_id, HostValue::Integer(2));
    let full = expect_err(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Integer(3))),
        "steering a full queue",
    );
    assert_eq!(full.code(), RuntimeErrorCode::RunInputRejected);
    assert!(
        full.message().contains("full"),
        "the rejection must explain the full queue: {}",
        full.message()
    );

    let dequeued = expect_input(
        runtime.take_run_input(&instance, &run_id),
        "dequeue from full queue",
    );
    assert_eq!(dequeued.sequence(), first);
    assert_eq!(dequeued.input(), &HostValue::Integer(1));

    let third = steer(&runtime, &run_id, HostValue::Integer(4));
    assert_eq!(next_sequence(second), third);
    assert_eq!(third.get(), 3);

    let full_again = expect_err(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Integer(5))),
        "steering the refilled queue",
    );
    assert_eq!(full_again.code(), RuntimeErrorCode::RunInputRejected);

    let second_dequeued =
        expect_input(runtime.take_run_input(&instance, &run_id), "second dequeue");
    assert_eq!(second_dequeued.sequence(), second);
    let third_dequeued = expect_input(runtime.take_run_input(&instance, &run_id), "third dequeue");
    assert_eq!(third_dequeued.sequence(), third);
    assert!(expect_ok(
        runtime.take_run_input(&instance, &run_id),
        "empty queue after rejection",
    )
    .is_none());

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the run");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");

    let generator = match ScriptedGenerator::with_text("scripted/model", "unused") {
        Ok(generator) => generator,
        Err(error) => panic!("{error}"),
    };
    let provider = Provider::new(Arc::new(generator));
    let zero = expect_err(
        Runtime::with_run_input_capacity(provider, 0),
        "zero per-run input capacity",
    );
    assert_eq!(zero.code(), RuntimeErrorCode::InvalidArgument);
}

#[test]
fn default_capacity_bounds_queue_and_keeps_receipts_ordered() {
    let (runtime, gate, entered) = gated_runtime(None);
    let instance = start_run_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let capacity = Runtime::DEFAULT_RUN_INPUT_CAPACITY;
    assert!(capacity > 0);
    for index in 0..capacity {
        let sequence = steer(&runtime, &run_id, HostValue::Integer(index as i64));
        assert_eq!(sequence.get(), index as u64 + 1);
    }
    let full = expect_err(
        runtime.steer_run(RunSteerRequest::new(
            run_id.clone(),
            HostValue::Integer(capacity as i64),
        )),
        "steer past the default capacity",
    );
    assert_eq!(full.code(), RuntimeErrorCode::RunInputRejected);
    assert!(full.message().contains("full"));

    let first = expect_input(
        runtime.take_run_input(&instance, &run_id),
        "dequeue first default-capacity input",
    );
    assert_eq!(first.sequence(), RunInputSequence::FIRST);
    assert_eq!(first.input(), &HostValue::Integer(0));
    let after_free = steer(&runtime, &run_id, HostValue::Integer(99));
    assert_eq!(after_free.get(), capacity as u64 + 1);

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the run");
    assert!(!runtime.is_run_active(&run_id));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn invalid_steer_inputs_are_rejected_without_consuming_a_sequence() {
    let limits = RealmLimits {
        value_limits: ValueLimits::new(2, 2, 8),
        ..RealmLimits::default()
    };
    let gate = ScriptedGate::new();
    let (entered_tx, entered) = channel();
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator
            .with_gate(gate.clone())
            .with_entry_signal(entered_tx),
        Err(error) => panic!("{error}"),
    };
    let provider = Provider::new(Arc::new(generator));
    let runtime = expect_ok(
        Runtime::with_lua_limits(provider, limits),
        "with_lua_limits",
    );
    let instance = start_run_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let too_deep = HostValue::Array(vec![HostValue::Array(vec![HostValue::Array(vec![
        HostValue::Null,
    ])])]);
    let too_many_items = HostValue::Array(vec![HostValue::Null; 3]);
    let too_many_entries = HostValue::map([
        ("a".to_owned(), HostValue::Null),
        ("b".to_owned(), HostValue::Null),
        ("c".to_owned(), HostValue::Null),
    ]);
    let invalid = [
        HostValue::Float(f64::NAN),
        HostValue::Float(f64::INFINITY),
        HostValue::String("123456789".to_owned()),
        HostValue::map([("123456789".to_owned(), HostValue::Null)]),
        too_deep,
        too_many_items,
        too_many_entries,
    ];
    for value in invalid {
        let error = expect_err(
            runtime.steer_run(RunSteerRequest::new(run_id.clone(), value)),
            "oversized steer input",
        );
        assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    }

    let first = steer(&runtime, &run_id, HostValue::String("ok".to_owned()));
    assert_eq!(first, RunInputSequence::FIRST);
    let dequeued = expect_input(
        runtime.take_run_input(&instance, &run_id),
        "dequeue after rejected inputs",
    );
    assert_eq!(dequeued.sequence(), first);
    assert_eq!(dequeued.input(), &HostValue::String("ok".to_owned()));

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the run");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn cancelling_a_run_rejects_later_steers_and_drops_pending_input() {
    let (runtime, gate, entered) = gated_runtime(None);
    let instance = start_run_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    assert_eq!(
        steer(&runtime, &run_id, HostValue::String("pending".to_owned())),
        RunInputSequence::FIRST
    );
    assert!(runtime.cancel_run(&run_id));

    let error = expect_err(
        runtime.steer_run(RunSteerRequest::new(
            run_id.clone(),
            HostValue::String("after cancel".to_owned()),
        )),
        "steer after cancel_run",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    let error = expect_err(
        runtime.take_run_input(&instance, &run_id),
        "take after cancel_run",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    let context = matching_context(&runtime, &instance, &run_id);
    let error = expect_err(
        runtime.take_run_input_for_context(&context),
        "context take after cancel_run",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    gate.open();
    let error = expect_err(block_on(handle.wait()), "waiting for the cancelled run");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));
    assert!(!runtime.cancel_run(&run_id));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn run_handle_cancel_rejects_later_steers_before_the_wait_returns() {
    let (runtime, gate, entered) = gated_runtime(None);
    let instance = start_run_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    assert_eq!(
        steer(&runtime, &run_id, HostValue::String("accepted".to_owned())),
        RunInputSequence::FIRST
    );
    handle.cancel();

    let error = expect_err(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Null)),
        "steer after RunHandle::cancel",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    let error = expect_err(
        runtime.take_run_input(&instance, &run_id),
        "take after RunHandle::cancel",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    assert!(runtime.is_run_active(&run_id));

    gate.open();
    let error = expect_err(block_on(handle.wait()), "waiting for the cancelled handle");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn dropping_a_run_handle_removes_the_queue_and_rejects_later_steers() {
    let (runtime, gate, entered) = gated_runtime(None);
    let instance = start_run_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    assert_eq!(
        steer(&runtime, &run_id, HostValue::String("queued".to_owned())),
        RunInputSequence::FIRST
    );
    drop(handle);
    assert!(!runtime.is_run_active(&run_id));

    let error = expect_err(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Null)),
        "steer after dropping the RunHandle",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    let error = expect_err(
        runtime.take_run_input(&instance, &run_id),
        "take after dropping the RunHandle",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    gate.open();
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn stopping_an_app_rejects_later_steers_and_clears_the_run_queue() {
    let (runtime, gate, entered) = gated_runtime(None);
    let instance = start_run_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    assert_eq!(
        steer(&runtime, &run_id, HostValue::String("queued".to_owned())),
        RunInputSequence::FIRST
    );
    let report = expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
    assert!(report.scope_closed());

    let error = expect_err(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Null)),
        "steer after stop_app",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    let error = expect_err(
        runtime.take_run_input(&instance, &run_id),
        "take after stop_app",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    gate.open();
    let error = expect_err(block_on(handle.wait()), "waiting after stop_app");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));
}

#[test]
fn failed_runs_reject_later_steers() {
    let (runtime, gate, entered) = gated_runtime(None);
    let instance = start_run_app(&runtime);
    let gated = start_gated_run(&runtime, &instance, &entered);
    gate.open();
    expect_ok(block_on(gated.wait()), "waiting for the gated run");

    let failing = expect_ok(
        runtime.start_run(&instance, "fail", HostValue::Null),
        "start failing run",
    );
    let run_id = failing.id().clone();
    let error = expect_err(block_on(failing.wait()), "waiting for the failing run");
    assert_eq!(error.code(), RuntimeErrorCode::LuaFailed);

    let error = expect_err(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Null)),
        "steer after failed run",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    let error = expect_err(
        runtime.take_run_input(&instance, &run_id),
        "take after failed run",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn a_foreign_runtime_run_id_is_rejected() {
    let (first_runtime, first_gate, first_entered) = gated_runtime(None);
    let (second_runtime, second_gate, second_entered) = gated_runtime(None);
    let first_instance = start_run_app(&first_runtime);
    let second_instance = start_run_app(&second_runtime);
    let first_handle = start_gated_run(&first_runtime, &first_instance, &first_entered);
    let second_handle = start_gated_run(&second_runtime, &second_instance, &second_entered);
    let first_run = first_handle.id().clone();
    let second_run = second_handle.id().clone();
    assert_ne!(
        first_run, second_run,
        "run identities must not collide across runtimes"
    );

    let error = expect_err(
        second_runtime.steer_run(RunSteerRequest::new(
            first_run.clone(),
            HostValue::String("foreign".to_owned()),
        )),
        "steering a run from another runtime",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    let error = expect_err(
        second_runtime.take_run_input(&first_instance, &first_run),
        "taking input for a run from another runtime",
    );
    assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);

    assert_eq!(
        steer(
            &second_runtime,
            &second_run,
            HostValue::String("local".to_owned())
        ),
        RunInputSequence::FIRST
    );
    assert_eq!(
        steer(
            &first_runtime,
            &first_run,
            HostValue::String("local".to_owned())
        ),
        RunInputSequence::FIRST
    );

    first_gate.open();
    second_gate.open();
    expect_ok(block_on(first_handle.wait()), "waiting for first run");
    expect_ok(block_on(second_handle.wait()), "waiting for second run");
    expect_ok(
        block_on(first_runtime.stop_app(&first_instance)),
        "stop first",
    );
    expect_ok(
        block_on(second_runtime.stop_app(&second_instance)),
        "stop second",
    );
}

#[test]
fn concurrent_steers_receive_unique_ordered_sequences_and_fifo_inputs() {
    let (runtime, gate, entered) = gated_runtime(None);
    let instance = start_run_app(&runtime);
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let count = 8u64;
    let mut workers = Vec::new();
    for index in 0..count {
        let runtime = runtime.handle();
        let run_id = run_id.clone();
        workers.push(thread::spawn(move || {
            let result = runtime.steer_run(RunSteerRequest::new(
                run_id,
                HostValue::Integer(index as i64),
            ));
            (index, result)
        }));
    }

    let mut receipts: BTreeMap<u64, i64> = BTreeMap::new();
    for worker in workers {
        let (index, result) = match worker.join() {
            Ok(result) => result,
            Err(_) => panic!("a steer worker panicked"),
        };
        let receipt = expect_ok(result, "concurrent steer_run");
        assert_eq!(receipt.protocol_version(), RunProtocolVersion::V1);
        assert_eq!(receipt.run_id(), &run_id);
        let sequence = receipt.sequence().get();
        assert!(
            receipts.insert(sequence, index as i64).is_none(),
            "each concurrent acceptance must receive a unique sequence"
        );
    }
    assert_eq!(receipts.len() as u64, count);

    for (expected_sequence, sequence) in (1u64..).zip(receipts.keys()) {
        assert_eq!(*sequence, expected_sequence);
    }

    for expected_sequence in 1..=count {
        let input = expect_input(
            runtime.take_run_input(&instance, &run_id),
            "fifo dequeue after concurrent steers",
        );
        assert_eq!(input.sequence().get(), expected_sequence);
        let value = match input.input().as_i64() {
            Some(value) => value,
            None => panic!("the dequeued concurrent input was not an integer: {input:?}"),
        };
        assert_eq!(
            receipts.get(&expected_sequence).copied(),
            Some(value),
            "FIFO order must match the sequence assigned at acceptance"
        );
    }
    let empty = expect_ok(
        runtime.take_run_input(&instance, &run_id),
        "empty queue after concurrent steers",
    );
    assert!(empty.is_none());

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the run");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}
