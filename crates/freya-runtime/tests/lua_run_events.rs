//! Transient run event stream, subscription cursors and lifecycle events.
//!
//! These tests drive the public runtime handle and a real Lua app kept active
//! behind a gated scripted provider. They assert ordered per-run sequences,
//! lifecycle and terminal events, cursor replay, bounded slow-subscriber lag,
//! wake and cancellation safety, payload validation and ownership rejections
//! without requiring the later Lua `freya.run` SDK, model streaming or Rune UI.

mod common;

use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    AppInstanceId, HostValue, LuaPackage, PackageSource, RealmLimits, RunEvent, RunEventKind,
    RunEventSequence, RunEventStreamOutcome, RunEventSubscription, RunHandle, RunId, RunState,
    RunStreamChunk, RunToolProgress, Runtime, RuntimeError, RuntimeErrorCode, ValueLimits,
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
freya.app.command("ready", function()
    return { ready = true }
end)
freya.app.command("fail", function()
    error("intentional failure")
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

fn expect_event(outcome: RunEventStreamOutcome, label: &str) -> RunEvent {
    match outcome {
        RunEventStreamOutcome::Event(event) => event,
        other => panic!("{label}: expected an event, got {other:?}"),
    }
}

fn expect_closed(outcome: RunEventStreamOutcome, label: &str) {
    match outcome {
        RunEventStreamOutcome::Closed => {}
        other => panic!("{label}: expected Closed, got {other:?}"),
    }
}

fn expect_lagged(outcome: RunEventStreamOutcome, label: &str) -> (u64, RunEventSequence) {
    match outcome {
        RunEventStreamOutcome::Lagged {
            skipped,
            resume_from,
        } => (skipped, resume_from),
        other => panic!("{label}: expected Lagged, got {other:?}"),
    }
}

fn next_sequence(sequence: RunEventSequence) -> RunEventSequence {
    match sequence.next() {
        Some(next) => next,
        None => panic!("the test sequence space was unexpectedly exhausted"),
    }
}

fn chunk_kind(stream: &str, payload: HostValue) -> RunEventKind {
    match RunStreamChunk::new(stream, payload) {
        Ok(chunk) => RunEventKind::StreamChunk(chunk),
        Err(error) => panic!("the test chunk must be valid: {error}"),
    }
}

fn progress_kind(tool: &str, payload: HostValue) -> RunEventKind {
    match RunToolProgress::new(tool, payload) {
        Ok(progress) => RunEventKind::ToolProgress(progress),
        Err(error) => panic!("the test progress must be valid: {error}"),
    }
}

fn chunk_payload(event: &RunEvent) -> HostValue {
    match event.kind() {
        RunEventKind::StreamChunk(chunk) => chunk.payload().clone(),
        other => panic!("expected a stream chunk event, got {other:?}"),
    }
}

fn expect_scripted_model_chunks(
    subscription: &mut RunEventSubscription,
    first_sequence: u64,
) -> Vec<RunEvent> {
    let expected = [
        ("start", HostValue::Map(BTreeMap::new())),
        ("text", HostValue::String("answer".to_owned())),
        ("end", HostValue::String("stop".to_owned())),
    ];
    let mut events = Vec::new();
    for (offset, (label, payload)) in expected.into_iter().enumerate() {
        let event = expect_event(block_on(subscription.next_event()), "model stream chunk");
        assert_eq!(event.sequence().get(), first_sequence + offset as u64);
        match event.kind() {
            RunEventKind::StreamChunk(chunk) => {
                assert_eq!(chunk.stream(), label);
                assert_eq!(chunk.payload(), &payload);
            }
            other => panic!("expected a model stream chunk, got {other:?}"),
        }
        events.push(event);
    }
    events
}

fn gated_runtime_with_limits(limits: Option<RealmLimits>) -> (Runtime, ScriptedGate, Receiver<()>) {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator
            .with_gate(gate.clone())
            .with_entry_signal(entered_tx),
        Err(error) => panic!("the scripted generator could not be built: {error}"),
    };
    let provider = Provider::new(Arc::new(generator));
    let runtime = match limits {
        Some(limits) => expect_ok(
            Runtime::with_lua_limits(provider, limits),
            "Runtime::with_lua_limits",
        ),
        None => Runtime::new(provider),
    };
    (runtime, gate, entered_rx)
}

fn gated_runtime() -> (Runtime, ScriptedGate, Receiver<()>) {
    gated_runtime_with_limits(None)
}

fn plain_runtime() -> Runtime {
    let generator = common::expect_ok(ScriptedGenerator::with_text("scripted/model", "unused"));
    Runtime::new(Provider::new(Arc::new(generator)))
}

fn start_app(runtime: &Runtime, name: &str) -> AppInstanceId {
    let app = LuaPackage::new(name, "1.0.0").with_source(PackageSource::inline(
        RUN_APP_SOURCE,
        "@lua.run.events/init.lua",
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

fn subscribe(runtime: &Runtime, run: &RunId, since: RunEventSequence) -> RunEventSubscription {
    expect_ok(
        runtime.subscribe_run_events(run, since),
        "subscribe_run_events",
    )
}

fn emit(runtime: &Runtime, run: &RunId, kind: RunEventKind) -> Result<RunEvent, RuntimeError> {
    runtime.emit_run_event(run, kind)
}

#[test]
fn emitting_events_assigns_ordered_sequences_and_completion_closes_the_stream() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.events.complete");
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let mut live = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    let running = expect_event(block_on(live.next_event()), "running event");
    assert_eq!(running.run_id(), &run_id);
    assert_eq!(running.instance_id(), &instance);
    assert_eq!(running.sequence(), RunEventSequence::FIRST);
    assert_eq!(running.kind(), &RunEventKind::State(RunState::Running));

    let first = expect_ok(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("hel".to_owned())),
        ),
        "first chunk emit",
    );
    assert_eq!(first.sequence().get(), 2);
    assert_eq!(first.kind().as_str(), "stream_chunk");
    let second = expect_ok(
        emit(
            &runtime,
            &run_id,
            progress_kind("search", HostValue::String("indexed".to_owned())),
        ),
        "tool progress emit",
    );
    assert_eq!(second.sequence().get(), 3);
    assert_eq!(second.kind().as_str(), "tool_progress");
    assert_eq!(first.instance_id(), &instance);

    assert_eq!(
        expect_event(block_on(live.next_event()), "live first chunk"),
        first
    );
    assert_eq!(
        expect_event(block_on(live.next_event()), "live tool progress"),
        second
    );

    gate.open();
    let outcome = expect_ok(block_on(handle.wait()), "waiting for the run");
    assert_eq!(outcome.run(), &run_id);
    assert!(!runtime.is_run_active(&run_id));

    let model_chunks = expect_scripted_model_chunks(&mut live, 4);
    assert_eq!(
        model_chunks
            .iter()
            .map(|event| event.kind().as_str())
            .collect::<Vec<_>>(),
        vec!["stream_chunk", "stream_chunk", "stream_chunk"]
    );
    let terminal = expect_event(block_on(live.next_event()), "completed event");
    assert_eq!(terminal.sequence().get(), 7);
    assert_eq!(terminal.kind(), &RunEventKind::State(RunState::Completed));
    expect_closed(block_on(live.next_event()), "completed stream close");

    let late = expect_err(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("late".to_owned())),
        ),
        "late emit after completion",
    );
    assert_eq!(late.code(), RuntimeErrorCode::RunNotFound);
    assert!(
        late.message().contains("terminal") || late.message().contains("closed"),
        "the late rejection must explain the closed terminal stream: {}",
        late.message()
    );

    let mut replay = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    let mut replayed = Vec::new();
    loop {
        match block_on(replay.next_event()) {
            RunEventStreamOutcome::Event(event) => replayed.push(event),
            RunEventStreamOutcome::Closed => break,
            other => panic!("unexpected replay outcome: {other:?}"),
        }
    }
    assert_eq!(
        replayed
            .iter()
            .map(|event| event.sequence().get())
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6, 7]
    );
    assert_eq!(
        replayed.last().map(|event| event.kind().clone()),
        Some(RunEventKind::State(RunState::Completed))
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn multiple_subscribers_replay_from_requested_cursors_without_duplicates() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.events.cursors");
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let mut first = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    let running = expect_event(block_on(first.next_event()), "first running event");
    assert_eq!(first.run_id(), &run_id);
    assert_eq!(first.next_sequence(), running.sequence().next());

    let second = expect_ok(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("one".to_owned())),
        ),
        "first chunk",
    );
    let third = expect_ok(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("two".to_owned())),
        ),
        "second chunk",
    );

    let mut replay = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    for expected in [running.sequence(), second.sequence(), third.sequence()] {
        let event = expect_event(block_on(replay.next_event()), "replayed event");
        assert_eq!(event.sequence(), expected);
    }
    assert_eq!(
        replay.next_sequence(),
        Some(next_sequence(third.sequence()))
    );

    let mut resume = subscribe(&runtime, &run_id, next_sequence(second.sequence()));
    let resumed = expect_event(block_on(resume.next_event()), "resumed event");
    assert_eq!(resumed, third);

    let fourth = expect_ok(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("three".to_owned())),
        ),
        "third chunk",
    );
    for expected in [second.sequence(), third.sequence(), fourth.sequence()] {
        let event = expect_event(block_on(first.next_event()), "first subscriber event");
        assert_eq!(event.sequence(), expected);
    }
    for subscription in [&mut replay, &mut resume] {
        let event = expect_event(block_on(subscription.next_event()), "live event");
        assert_eq!(event, fourth);
    }

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the run");
    let first_model = expect_scripted_model_chunks(&mut first, 5);
    assert_eq!(expect_scripted_model_chunks(&mut replay, 5), first_model);
    assert_eq!(expect_scripted_model_chunks(&mut resume, 5), first_model);
    let terminal = expect_event(block_on(first.next_event()), "terminal event");
    assert_eq!(terminal.sequence().get(), 8);
    assert_eq!(terminal.kind(), &RunEventKind::State(RunState::Completed));
    for subscription in [&mut replay, &mut resume] {
        let event = expect_event(block_on(subscription.next_event()), "terminal event");
        assert_eq!(event, terminal);
        expect_closed(block_on(subscription.next_event()), "closed after terminal");
    }
    expect_closed(block_on(first.next_event()), "first closed after terminal");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn concurrent_emits_assign_unique_ordered_sequences_and_all_subscribers_see_them() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.events.concurrent");
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let mut first = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    let mut second = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    assert_eq!(
        expect_event(block_on(first.next_event()), "first running").sequence(),
        RunEventSequence::FIRST
    );
    assert_eq!(
        expect_event(block_on(second.next_event()), "second running").sequence(),
        RunEventSequence::FIRST
    );

    let count = 8u64;
    let mut workers = Vec::new();
    for index in 0..count {
        let runtime = runtime.handle();
        let run_id = run_id.clone();
        workers.push(thread::spawn(move || {
            let kind = chunk_kind("output", HostValue::Integer(index as i64));
            let result = runtime.emit_run_event(&run_id, kind);
            (index, result)
        }));
    }

    let mut by_sequence: BTreeMap<u64, i64> = BTreeMap::new();
    for worker in workers {
        let (index, result) = match worker.join() {
            Ok(result) => result,
            Err(_) => panic!("an emit worker panicked"),
        };
        let event = expect_ok(result, "concurrent emit");
        assert_eq!(event.run_id(), &run_id);
        assert_eq!(event.instance_id(), &instance);
        let sequence = event.sequence().get();
        assert!(
            by_sequence.insert(sequence, index as i64).is_none(),
            "each concurrent emit must receive a unique sequence"
        );
        assert_eq!(chunk_payload(&event), HostValue::Integer(index as i64));
    }
    assert_eq!(by_sequence.len() as u64, count);
    for (expected, sequence) in (2u64..).zip(by_sequence.keys()) {
        assert_eq!(*sequence, expected);
    }

    let mut first_seen = Vec::new();
    let mut second_seen = Vec::new();
    for expected in 2..=count + 1 {
        let first_event = expect_event(block_on(first.next_event()), "first subscriber event");
        let second_event = expect_event(block_on(second.next_event()), "second subscriber event");
        assert_eq!(first_event.sequence().get(), expected);
        assert_eq!(second_event.sequence().get(), expected);
        assert_eq!(first_event, second_event);
        first_seen.push(first_event);
        second_seen.push(second_event);
    }
    assert_eq!(first_seen, second_seen);
    for event in &first_seen {
        assert_eq!(
            by_sequence.get(&event.sequence().get()),
            Some(&match chunk_payload(event) {
                HostValue::Integer(value) => value,
                other => panic!("expected an integer chunk payload, got {other:?}"),
            })
        );
    }

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the run");
    let first_model = expect_scripted_model_chunks(&mut first, count + 2);
    let second_model = expect_scripted_model_chunks(&mut second, count + 2);
    assert_eq!(first_model, second_model);
    for subscription in [&mut first, &mut second] {
        let terminal = expect_event(block_on(subscription.next_event()), "terminal event");
        assert_eq!(terminal.sequence().get(), count + 5);
        assert_eq!(terminal.kind(), &RunEventKind::State(RunState::Completed));
        expect_closed(block_on(subscription.next_event()), "closed stream");
    }
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn a_slow_subscriber_reports_bounded_lag_while_healthy_order_is_preserved() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.events.lag");
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();
    let capacity = Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY;

    let mut slow = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    let mut healthy = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    assert_eq!(
        expect_event(block_on(healthy.next_event()), "healthy running").sequence(),
        RunEventSequence::FIRST
    );

    let emitted = capacity + 2;
    for index in 0..emitted {
        let published = expect_ok(
            emit(
                &runtime,
                &run_id,
                chunk_kind("output", HostValue::Integer(index as i64)),
            ),
            "streaming emit",
        );
        assert_eq!(published.sequence().get(), index as u64 + 2);
        let observed = expect_event(block_on(healthy.next_event()), "healthy event");
        assert_eq!(observed, published);
    }

    let (skipped, resume_from) = expect_lagged(block_on(slow.next_event()), "slow subscriber lag");
    assert_eq!(
        skipped, 3,
        "running and the first two chunks were overwritten in the bounded ring"
    );
    assert_eq!(resume_from.get(), 4);

    let mut resumed = Vec::new();
    for _ in 0..capacity {
        let event = expect_event(block_on(slow.next_event()), "slow retained event");
        resumed.push(event.sequence().get());
    }
    assert_eq!(
        resumed,
        (4..=(capacity as u64 + 3)).collect::<Vec<_>>(),
        "a lagging subscriber resumes in contiguous retained order"
    );

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the run");
    let model_sequence = capacity as u64 + 4;
    let slow_model = expect_scripted_model_chunks(&mut slow, model_sequence);
    let healthy_model = expect_scripted_model_chunks(&mut healthy, model_sequence);
    assert_eq!(slow_model, healthy_model);
    let terminal_sequence = capacity as u64 + 7;
    let slow_terminal = expect_event(block_on(slow.next_event()), "slow terminal");
    let healthy_terminal = expect_event(block_on(healthy.next_event()), "healthy terminal");
    assert_eq!(slow_terminal, healthy_terminal);
    assert_eq!(slow_terminal.sequence().get(), terminal_sequence);
    assert_eq!(
        slow_terminal.kind(),
        &RunEventKind::State(RunState::Completed)
    );
    expect_closed(block_on(slow.next_event()), "slow closed");
    expect_closed(block_on(healthy.next_event()), "healthy closed");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn terminal_events_close_streams_and_wake_waiting_subscribers_without_polling() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.events.wake");
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let mut subscription = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    assert_eq!(
        expect_event(block_on(subscription.next_event()), "running event").sequence(),
        RunEventSequence::FIRST
    );

    let (started_tx, started_rx) = channel();
    let (result_tx, result_rx) = channel();
    let waiter = thread::spawn(move || {
        if started_tx.send(()).is_err() {
            return;
        }
        let mut events = Vec::new();
        loop {
            match block_on(subscription.next_event()) {
                RunEventStreamOutcome::Event(event) => events.push(event),
                RunEventStreamOutcome::Closed => break,
                RunEventStreamOutcome::Lagged { .. } => {
                    panic!("the waiting subscriber must not lag");
                }
            }
        }
        let _sent = result_tx.send(events);
    });
    match started_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the waiting subscriber did not start"),
        Err(RecvTimeoutError::Disconnected) => panic!("the waiting subscriber disconnected"),
    }

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the run");
    let events = match result_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(events) => events,
        Err(RecvTimeoutError::Timeout) => panic!("the waiting subscriber was never woken"),
        Err(RecvTimeoutError::Disconnected) => panic!("the waiting subscriber dropped its result"),
    };
    match waiter.join() {
        Ok(()) => {}
        Err(_) => panic!("the waiting subscriber panicked"),
    }
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].sequence().get(), 2);
    assert_eq!(events[1].sequence().get(), 3);
    assert_eq!(events[2].sequence().get(), 4);
    assert_eq!(events[3].sequence().get(), 5);
    assert_eq!(events[3].kind(), &RunEventKind::State(RunState::Completed));
    for (event, (label, payload)) in events[..3].iter().zip([
        ("start", HostValue::Map(BTreeMap::new())),
        ("text", HostValue::String("answer".to_owned())),
        ("end", HostValue::String("stop".to_owned())),
    ]) {
        match event.kind() {
            RunEventKind::StreamChunk(chunk) => {
                assert_eq!(chunk.stream(), label);
                assert_eq!(chunk.payload(), &payload);
            }
            other => panic!("expected a model stream chunk, got {other:?}"),
        }
    }
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn cancelling_a_run_emits_cancelling_and_cancelled_and_rejects_later_emits() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.events.cancel");
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let mut subscription = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    assert_eq!(
        expect_event(block_on(subscription.next_event()), "running").sequence(),
        RunEventSequence::FIRST
    );
    let chunk = expect_ok(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("partial".to_owned())),
        ),
        "pre-cancel chunk",
    );
    assert_eq!(chunk.sequence().get(), 2);
    assert_eq!(
        expect_event(block_on(subscription.next_event()), "popped chunk"),
        chunk
    );

    handle.cancel();
    let cancelling = expect_event(block_on(subscription.next_event()), "cancelling event");
    assert_eq!(cancelling.sequence().get(), 3);
    assert_eq!(
        cancelling.kind(),
        &RunEventKind::State(RunState::Cancelling)
    );

    let rejected = expect_err(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("after cancel".to_owned())),
        ),
        "emit while cancelling",
    );
    assert_eq!(rejected.code(), RuntimeErrorCode::EventFailed);
    assert!(
        rejected.message().contains("cancelling"),
        "the rejection must explain the cancelling state: {}",
        rejected.message()
    );
    assert!(
        runtime.cancel_run(&run_id),
        "an already cancelling run is still active until it terminates"
    );

    gate.open();
    let error = expect_err(block_on(handle.wait()), "waiting for the cancelled run");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));

    let cancelled = expect_event(block_on(subscription.next_event()), "cancelled event");
    assert_eq!(cancelled.sequence().get(), 4);
    assert_eq!(cancelled.kind(), &RunEventKind::State(RunState::Cancelled));
    expect_closed(block_on(subscription.next_event()), "closed after cancel");

    assert!(!runtime.cancel_run(&run_id));
    let late = expect_err(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("late".to_owned())),
        ),
        "late emit after cancel",
    );
    assert_eq!(late.code(), RuntimeErrorCode::RunNotFound);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn dropping_a_run_handle_emits_cancelling_and_cancelled_and_removes_the_run() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.events.drop");
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let mut subscription = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    assert_eq!(
        expect_event(block_on(subscription.next_event()), "running").sequence(),
        RunEventSequence::FIRST
    );
    let chunk = expect_ok(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("before drop".to_owned())),
        ),
        "pre-drop chunk",
    );
    assert_eq!(
        expect_event(block_on(subscription.next_event()), "pre-drop chunk"),
        chunk
    );

    drop(handle);
    assert!(!runtime.is_run_active(&run_id));

    let cancelling = expect_event(block_on(subscription.next_event()), "cancelling on drop");
    assert_eq!(cancelling.sequence().get(), 3);
    assert_eq!(
        cancelling.kind(),
        &RunEventKind::State(RunState::Cancelling)
    );

    let cancelled = expect_event(block_on(subscription.next_event()), "cancelled on drop");
    assert_eq!(cancelled.sequence().get(), 4);
    assert_eq!(cancelled.kind(), &RunEventKind::State(RunState::Cancelled));
    expect_closed(block_on(subscription.next_event()), "closed after drop");

    let late = expect_err(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("late".to_owned())),
        ),
        "late emit after drop",
    );
    assert_eq!(late.code(), RuntimeErrorCode::RunNotFound);

    let mut replay = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    assert_eq!(
        expect_event(block_on(replay.next_event()), "replayed running").kind(),
        &RunEventKind::State(RunState::Running)
    );
    loop {
        match block_on(replay.next_event()) {
            RunEventStreamOutcome::Event(_) => {}
            RunEventStreamOutcome::Closed => break,
            other => panic!("unexpected replay outcome after drop: {other:?}"),
        }
    }

    gate.open();
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn stopping_an_app_emits_cancelling_and_terminal_cancelled_state() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.events.stop");
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let mut subscription = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    assert_eq!(
        expect_event(block_on(subscription.next_event()), "running").sequence(),
        RunEventSequence::FIRST
    );

    let report = expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
    assert!(report.scope_closed());
    let cancelling = expect_event(block_on(subscription.next_event()), "cancelling on stop");
    assert_eq!(cancelling.sequence().get(), 2);
    assert_eq!(
        cancelling.kind(),
        &RunEventKind::State(RunState::Cancelling)
    );

    let rejected = expect_err(
        emit(
            &runtime,
            &run_id,
            chunk_kind("output", HostValue::String("after stop".to_owned())),
        ),
        "emit after stop_app",
    );
    assert_eq!(rejected.code(), RuntimeErrorCode::EventFailed);

    gate.open();
    let error = expect_err(block_on(handle.wait()), "waiting after stop_app");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));

    let cancelled = expect_event(block_on(subscription.next_event()), "cancelled on stop");
    assert_eq!(cancelled.sequence().get(), 3);
    assert_eq!(cancelled.kind(), &RunEventKind::State(RunState::Cancelled));
    expect_closed(block_on(subscription.next_event()), "closed after stop");
}

#[test]
fn failed_and_fast_completed_runs_replay_terminal_history_after_close() {
    let runtime = plain_runtime();
    let instance = start_app(&runtime, "lua.run.events.terminals");

    let completed = expect_ok(
        runtime.start_run(&instance, "ready", HostValue::Null),
        "start completed run",
    );
    let completed_run = completed.id().clone();
    expect_ok(block_on(completed.wait()), "wait completed run");
    let mut completed_events = subscribe(&runtime, &completed_run, RunEventSequence::FIRST);
    let mut completed_kinds = Vec::new();
    loop {
        match block_on(completed_events.next_event()) {
            RunEventStreamOutcome::Event(event) => {
                completed_kinds.push((event.sequence().get(), event.kind().clone()))
            }
            RunEventStreamOutcome::Closed => break,
            other => panic!("unexpected completed replay outcome: {other:?}"),
        }
    }
    assert_eq!(
        completed_kinds,
        vec![
            (1, RunEventKind::State(RunState::Running)),
            (2, RunEventKind::State(RunState::Completed)),
        ]
    );
    let late_completed = expect_err(
        emit(
            &runtime,
            &completed_run,
            chunk_kind("output", HostValue::String("late".to_owned())),
        ),
        "emit after completed run",
    );
    assert_eq!(late_completed.code(), RuntimeErrorCode::RunNotFound);
    assert!(late_completed.message().contains("terminal"));

    let failed = expect_ok(
        runtime.start_run(&instance, "fail", HostValue::Null),
        "start failed run",
    );
    let failed_run = failed.id().clone();
    let error = expect_err(block_on(failed.wait()), "wait failed run");
    assert_eq!(error.code(), RuntimeErrorCode::LuaFailed);
    let mut failed_events = subscribe(&runtime, &failed_run, RunEventSequence::FIRST);
    let mut failed_kinds = Vec::new();
    loop {
        match block_on(failed_events.next_event()) {
            RunEventStreamOutcome::Event(event) => {
                failed_kinds.push((event.sequence().get(), event.kind().clone()));
            }
            RunEventStreamOutcome::Closed => break,
            other => panic!("unexpected failed replay outcome: {other:?}"),
        }
    }
    assert_eq!(
        failed_kinds,
        vec![
            (1, RunEventKind::State(RunState::Running)),
            (2, RunEventKind::State(RunState::Failed)),
        ]
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn transient_run_events_are_not_durable_and_evicted_or_foreign_runs_are_not_found() {
    let runtime = plain_runtime();
    let instance = start_app(&runtime, "lua.run.events.retention");
    let retention = Runtime::DEFAULT_RETAINED_RUN_EVENT_STREAMS;
    let mut first_run = None;
    let mut last_run = None;
    for index in 0..=retention {
        let handle = expect_ok(
            runtime.start_run(&instance, "ready", HostValue::Null),
            "start retained run",
        );
        let run_id = handle.id().clone();
        if index == 0 {
            first_run = Some(run_id.clone());
        }
        last_run = Some(run_id);
        expect_ok(block_on(handle.wait()), "wait retained run");
    }
    let first_run = match first_run {
        Some(run) => run,
        None => panic!("the retention loop must start at least one run"),
    };
    let last_run = match last_run {
        Some(run) => run,
        None => panic!("the retention loop must record the last run"),
    };

    let evicted_subscription = expect_err(
        runtime.subscribe_run_events(&first_run, RunEventSequence::FIRST),
        "subscribe to an evicted closed stream",
    );
    assert_eq!(evicted_subscription.code(), RuntimeErrorCode::RunNotFound);
    let evicted_emit = expect_err(
        emit(
            &runtime,
            &first_run,
            chunk_kind("output", HostValue::String("late".to_owned())),
        ),
        "emit to an evicted closed run",
    );
    assert_eq!(evicted_emit.code(), RuntimeErrorCode::RunNotFound);

    let mut retained = subscribe(&runtime, &last_run, RunEventSequence::FIRST);
    assert_eq!(
        expect_event(block_on(retained.next_event()), "retained running").sequence(),
        RunEventSequence::FIRST
    );
    let terminal = expect_event(block_on(retained.next_event()), "retained terminal");
    assert_eq!(terminal.kind(), &RunEventKind::State(RunState::Completed));
    expect_closed(block_on(retained.next_event()), "retained closed");

    let foreign_runtime = plain_runtime();
    let foreign_instance = start_app(&foreign_runtime, "lua.run.events.foreign");
    let foreign_handle = expect_ok(
        foreign_runtime.start_run(&foreign_instance, "ready", HostValue::Null),
        "start foreign run",
    );
    let foreign_run = foreign_handle.id().clone();
    expect_ok(block_on(foreign_handle.wait()), "wait foreign run");

    let foreign_subscription = expect_err(
        runtime.subscribe_run_events(&foreign_run, RunEventSequence::FIRST),
        "subscribe to a foreign run",
    );
    assert_eq!(foreign_subscription.code(), RuntimeErrorCode::RunNotFound);
    let foreign_emit = expect_err(
        emit(
            &runtime,
            &foreign_run,
            chunk_kind("output", HostValue::String("foreign".to_owned())),
        ),
        "emit to a foreign run",
    );
    assert_eq!(foreign_emit.code(), RuntimeErrorCode::RunNotFound);

    expect_ok(block_on(runtime.stop_app(&instance)), "stop ordinary app");
    expect_ok(
        block_on(foreign_runtime.stop_app(&foreign_instance)),
        "stop foreign app",
    );
}

#[test]
fn payload_and_state_validation_rejects_without_consuming_sequences() {
    let limits = RealmLimits {
        value_limits: ValueLimits::new(2, 2, 8),
        ..RealmLimits::default()
    };
    let (runtime, gate, entered) = gated_runtime_with_limits(Some(limits));
    let instance = start_app(&runtime, "lua.run.events.limits");
    let handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = handle.id().clone();

    let mut subscription = subscribe(&runtime, &run_id, RunEventSequence::FIRST);
    assert_eq!(
        expect_event(block_on(subscription.next_event()), "running").sequence(),
        RunEventSequence::FIRST
    );

    let too_deep = HostValue::Array(vec![HostValue::Array(vec![HostValue::Array(vec![
        HostValue::Null,
    ])])]);
    let invalid = [
        chunk_kind("answer", HostValue::Float(f64::NAN)),
        progress_kind("search", HostValue::Float(f64::INFINITY)),
        chunk_kind("answer", HostValue::String("123456789".to_owned())),
        progress_kind(
            "search",
            HostValue::map([("123456789".to_owned(), HostValue::Null)]),
        ),
        chunk_kind("answer", HostValue::Array(vec![HostValue::Null; 3])),
        progress_kind("search", too_deep),
        chunk_kind(
            "answer",
            HostValue::map([
                ("a".to_owned(), HostValue::Null),
                ("b".to_owned(), HostValue::Null),
                ("c".to_owned(), HostValue::Null),
            ]),
        ),
        RunEventKind::State(RunState::Completed),
    ];
    for kind in invalid {
        let error = expect_err(emit(&runtime, &run_id, kind), "invalid run event");
        assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    }

    let max_stream = "a".repeat(RunStreamChunk::MAX_STREAM_LABEL_BYTES);
    let valid_chunk = chunk_kind(&max_stream, HostValue::String("ok".to_owned()));
    let emitted = expect_ok(emit(&runtime, &run_id, valid_chunk.clone()), "valid chunk");
    assert_eq!(
        emitted.sequence().get(),
        2,
        "rejected events must not consume a sequence"
    );
    assert_eq!(
        expect_event(block_on(subscription.next_event()), "valid event"),
        emitted
    );

    let max_tool = "b".repeat(RunToolProgress::MAX_TOOL_NAME_BYTES);
    let valid_progress = progress_kind(&max_tool, HostValue::String("ok".to_owned()));
    let emitted = expect_ok(emit(&runtime, &run_id, valid_progress), "valid progress");
    assert_eq!(
        emitted.sequence().get(),
        3,
        "rejected state events must not consume a sequence"
    );
    assert_eq!(
        expect_event(block_on(subscription.next_event()), "valid progress"),
        emitted
    );

    for invalid_label in [
        "c".repeat(RunStreamChunk::MAX_STREAM_LABEL_BYTES + 1),
        String::new(),
    ] {
        let error = expect_err(
            RunStreamChunk::new(invalid_label, HostValue::Null),
            "invalid stream label",
        );
        assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    }
    for invalid_tool in [
        "d".repeat(RunToolProgress::MAX_TOOL_NAME_BYTES + 1),
        String::new(),
    ] {
        let error = expect_err(
            RunToolProgress::new(invalid_tool, HostValue::Null),
            "invalid tool name",
        );
        assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    }

    gate.open();
    expect_ok(block_on(handle.wait()), "waiting for the run");
    let model_chunks = expect_scripted_model_chunks(&mut subscription, 4);
    assert_eq!(model_chunks.len(), 3);
    let terminal = expect_event(block_on(subscription.next_event()), "terminal");
    assert_eq!(terminal.sequence().get(), 7);
    expect_closed(block_on(subscription.next_event()), "closed");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}
