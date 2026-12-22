//! Runtime model streaming into transient per-run RunEvent streams.
//!
//! These tests use a deterministic streaming purr-kit `Generator` with an
//! explicit gate and close signal. They assert ordered live chunks, parity
//! with the non-streaming response, stable labels and bounded payloads, no
//! durable EventLog chunk facts, non-streaming calls outside an active run,
//! provider stream errors, unsupported-stream fallback, cancellation and stop
//! while gated, and non-blocking slow-subscriber lag.

mod common;

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use freya_capabilities::ScriptedGate;
use freya_runtime::{
    AppInstanceId, CallContext, EventLogEntry, EventLogKind, EventSequence, EventStreamId,
    HostValue, LuaPackage, ModelStreamLabel, PackageSource, RealmLimits, RunEvent, RunEventKind,
    RunEventSequence, RunEventStreamOutcome, RunEventSubscription, RunId, RunState, RunStreamChunk,
    Runtime, RuntimeErrorCode, RuntimeHandle, ValueLimits,
};
use purr_kit::inference::{
    FinishReason, GenerateResponse, Generator, ModelRef, ModelRequest, Outcome, Provider, Stream,
    StreamEvent, Usage,
};
use purr_kit::message::{Content, Message, Part, Role, ToolArguments, ToolCall, ToolName};
use purr_kit::{Error, ErrorKind};

use common::block_on;

const RUN_APP_SOURCE: &str = r#"
freya.app.command("run", function(input)
    local reply = freya.llm.generate({ prompt = input.prompt, model = "scripted/model" })
    local calls = {}
    for index, call in ipairs(reply.tool_calls) do
        calls[index] = { id = call.id, name = call.name, args = call.arguments }
    end
    return {
        text = reply.text,
        model = reply.model,
        finish = reply.finish,
        calls = calls
    }
end)
freya.app.command("ready", function()
    return { ready = true }
end)
"#;

const BOUNDED_APP_SOURCE: &str = r#"
freya.app.command("run", function()
    local reply = freya.llm.generate({ prompt = "go", model = "scripted/model" })
    return { ok = reply.text == "ok" }
end)
"#;

type StreamScript = (
    Vec<purr_kit::Result<StreamEvent>>,
    purr_kit::Result<GenerateResponse>,
);

struct StreamingGenerator {
    stream: Option<Result<StreamScript, Error>>,
    whole: Result<GenerateResponse, Error>,
    pause: Option<(usize, ScriptedGate)>,
    generate_calls: AtomicUsize,
    stream_calls: AtomicUsize,
    closed: Arc<AtomicBool>,
    close_signal: Arc<Mutex<Option<Sender<()>>>>,
}

impl StreamingGenerator {
    fn new(
        stream: Option<Result<StreamScript, Error>>,
        whole: Result<GenerateResponse, Error>,
    ) -> Self {
        Self {
            stream,
            whole,
            pause: None,
            generate_calls: AtomicUsize::new(0),
            stream_calls: AtomicUsize::new(0),
            closed: Arc::new(AtomicBool::new(false)),
            close_signal: Arc::new(Mutex::new(None)),
        }
    }

    fn with_pause(mut self, index: usize, gate: ScriptedGate) -> Self {
        self.pause = Some((index, gate));
        self
    }

    fn with_close_signal(self, sender: Sender<()>) -> Self {
        *lock(&self.close_signal) = Some(sender);
        self
    }

    fn closed_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.closed)
    }

    fn generate_calls(&self) -> usize {
        self.generate_calls.load(Ordering::SeqCst)
    }

    fn stream_calls(&self) -> usize {
        self.stream_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Generator for StreamingGenerator {
    async fn generate(
        &self,
        _model: &ModelRef,
        _request: ModelRequest,
    ) -> purr_kit::Result<GenerateResponse> {
        self.generate_calls.fetch_add(1, Ordering::SeqCst);
        match &self.whole {
            Ok(response) => Ok(response.clone()),
            Err(error) => Err(error.clone()),
        }
    }

    async fn generate_stream(
        &self,
        _model: &ModelRef,
        _request: ModelRequest,
    ) -> purr_kit::Result<Box<dyn Stream>> {
        self.stream_calls.fetch_add(1, Ordering::SeqCst);
        match &self.stream {
            Some(Ok((events, answer))) => Ok(Box::new(StreamingRun {
                events: events.iter().cloned().collect(),
                answer: answer.clone(),
                pause: self.pause.clone(),
                next_index: 0,
                finished: false,
                closed: Arc::clone(&self.closed),
                close_signal: Arc::clone(&self.close_signal),
            })),
            Some(Err(error)) => Err(error.clone()),
            None => Err(Error::new(
                ErrorKind::Unsupported,
                "this test provider does not stream",
            )),
        }
    }
}

struct StreamingRun {
    events: VecDeque<purr_kit::Result<StreamEvent>>,
    answer: purr_kit::Result<GenerateResponse>,
    pause: Option<(usize, ScriptedGate)>,
    next_index: usize,
    finished: bool,
    closed: Arc<AtomicBool>,
    close_signal: Arc<Mutex<Option<Sender<()>>>>,
}

#[async_trait]
impl Stream for StreamingRun {
    async fn next(&mut self) -> Option<purr_kit::Result<StreamEvent>> {
        let index = self.next_index;
        self.next_index += 1;
        if let Some((pause_index, gate)) = &self.pause {
            if index == *pause_index {
                gate.wait().await;
            }
        }
        let event = self.events.pop_front();
        if event.is_none() {
            self.finished = true;
        }
        event
    }

    fn result(self: Box<Self>) -> purr_kit::Result<GenerateResponse> {
        if self.finished {
            self.answer
        } else {
            Err(Error::new(
                ErrorKind::Internal,
                "the test stream was asked for a result before it ended",
            ))
        }
    }

    async fn close(self: Box<Self>) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(sender) = lock(&self.close_signal).take() {
            let _sent = sender.send(());
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{label}: {error}"),
    }
}

fn expect_err<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> E {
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

fn wait_signal(receiver: &Receiver<()>, label: &str) {
    match receiver.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("{label}: timed out"),
        Err(RecvTimeoutError::Disconnected) => panic!("{label}: sender disconnected"),
    }
}

fn model_ref() -> ModelRef {
    match ModelRef::new("scripted/model") {
        Ok(model) => model,
        Err(error) => panic!("the test model reference must be valid: {error}"),
    }
}

fn text_response(text: &str, finish: FinishReason) -> GenerateResponse {
    GenerateResponse {
        model: model_ref(),
        message: Message::assistant(text),
        finish,
        outcome: Outcome::default(),
        warnings: Vec::new(),
    }
}

fn tool_response() -> GenerateResponse {
    let name = match ToolName::new("search") {
        Ok(name) => name,
        Err(error) => panic!("the test tool name must be valid: {error}"),
    };
    let arguments = match ToolArguments::new("{\"q\":\"x\"}") {
        Ok(arguments) => arguments,
        Err(error) => panic!("the test tool arguments must be valid: {error}"),
    };
    let call = ToolCall {
        id: "call_1".to_owned(),
        name,
        arguments,
    };
    GenerateResponse {
        model: model_ref(),
        message: Message {
            role: Role::Assistant,
            content: Content::new([
                Part::Text {
                    text: "hello".to_owned(),
                },
                Part::ToolCall { call },
            ]),
            metadata: None,
        },
        finish: FinishReason::ToolCalls,
        outcome: Outcome::default(),
        warnings: Vec::new(),
    }
}

fn rich_stream_script() -> StreamScript {
    (
        vec![
            Ok(StreamEvent::Start {
                request_id: Some("req-1".to_owned()),
                response_id: Some("resp-1".to_owned()),
            }),
            Ok(StreamEvent::Text {
                index: 0,
                text: "hel".to_owned(),
            }),
            Ok(StreamEvent::Reasoning {
                index: 1,
                text: "think".to_owned(),
                signature: None,
                id: None,
                source: None,
            }),
            Ok(StreamEvent::ToolCall {
                index: 2,
                id: Some("call_1".to_owned()),
                name: Some("search".to_owned()),
                args: "{\"q\":".to_owned(),
            }),
            Ok(StreamEvent::ToolCall {
                index: 2,
                id: None,
                name: None,
                args: "\"x\"}".to_owned(),
            }),
            Ok(StreamEvent::PartEnd { index: 0 }),
            Ok(StreamEvent::Usage {
                usage: Usage {
                    input_tokens: 2,
                    output_tokens: 3,
                    ..Usage::default()
                },
            }),
            Ok(StreamEvent::End {
                finish: FinishReason::ToolCalls,
            }),
        ],
        Ok(tool_response()),
    )
}

fn gate_script(text: &str) -> StreamScript {
    (
        vec![
            Ok(StreamEvent::Start {
                request_id: None,
                response_id: None,
            }),
            Ok(StreamEvent::Text {
                index: 0,
                text: "hel".to_owned(),
            }),
            Ok(StreamEvent::Text {
                index: 0,
                text: "lo".to_owned(),
            }),
            Ok(StreamEvent::End {
                finish: FinishReason::Stop,
            }),
        ],
        Ok(text_response(text, FinishReason::Stop)),
    )
}

fn start_app(runtime: &Runtime, id: &str, source: &str) -> AppInstanceId {
    let package = LuaPackage::new(id, "1.0.0")
        .with_source(PackageSource::inline(source, format!("@{id}/init.lua")));
    common::expect_ok(block_on(runtime.start_app(package, Vec::new())))
}

fn subscribe(runtime: &Runtime, run: &RunId) -> RunEventSubscription {
    expect_ok(
        runtime.subscribe_run_events(run, RunEventSequence::FIRST),
        "subscribe_run_events",
    )
}

fn run_input() -> HostValue {
    HostValue::map([("prompt".to_owned(), HostValue::String("go".to_owned()))])
}

fn chunk<'a>(event: &'a RunEvent, label: &str) -> &'a RunStreamChunk {
    match event.kind() {
        RunEventKind::StreamChunk(chunk) => {
            assert_eq!(chunk.stream(), label);
            chunk
        }
        other => panic!("expected a stream chunk event, got {other:?}"),
    }
}

fn payload_map(chunk: &RunStreamChunk) -> &BTreeMap<String, HostValue> {
    match chunk.payload() {
        HostValue::Map(map) => map,
        other => panic!("expected a map payload, got {other:?}"),
    }
}

fn payload_string(chunk: &RunStreamChunk) -> &str {
    match chunk.payload() {
        HostValue::String(text) => text,
        other => panic!("expected a string payload, got {other:?}"),
    }
}

fn replay_until_closed(subscription: &mut RunEventSubscription) -> Vec<RunEvent> {
    let mut events = Vec::new();
    loop {
        match block_on(subscription.next_event()) {
            RunEventStreamOutcome::Event(event) => events.push(event),
            RunEventStreamOutcome::Closed => break,
            other => panic!("unexpected replay outcome: {other:?}"),
        }
    }
    assert_contiguous(&events, "replayed run events");
    events
}

fn assert_contiguous(events: &[RunEvent], label: &str) {
    for (offset, event) in events.iter().enumerate() {
        assert_eq!(
            event.sequence().get(),
            offset as u64 + 1,
            "{label}: sequences must be contiguous"
        );
    }
}

fn assert_no_chunks_after_cancelling(events: &[RunEvent]) {
    let cancelling = events
        .iter()
        .position(|event| event.kind() == &RunEventKind::State(RunState::Cancelling))
        .unwrap_or_else(|| panic!("the replayed stream lost its Cancelling state"));
    for event in &events[cancelling + 1..] {
        assert!(
            !matches!(event.kind(), RunEventKind::StreamChunk(_)),
            "a stream chunk followed Cancelling: {event:?}"
        );
    }
}

fn read_durable_events(
    runtime: &Runtime,
    instance: &AppInstanceId,
    stream: &EventStreamId,
) -> Vec<EventLogEntry> {
    let mut entries = Vec::new();
    let mut after: Option<EventSequence> = None;
    loop {
        let page = expect_ok(
            runtime.read_events(instance, stream, after, 64),
            "read durable events",
        );
        if page.is_empty() {
            break;
        }
        after = page.last().map(EventLogEntry::sequence);
        entries.extend(page);
    }
    entries
}

fn run_durable_events(
    runtime: &Runtime,
    instance: &AppInstanceId,
    run: &RunId,
) -> Vec<EventLogEntry> {
    let stream = expect_ok(RuntimeHandle::run_event_stream(run), "run durable stream");
    read_durable_events(runtime, instance, &stream)
}

fn durable_states(entries: &[EventLogEntry]) -> Vec<RunState> {
    entries
        .iter()
        .filter_map(|entry| match entry.kind() {
            EventLogKind::RunStatusChange(change) => Some(change.state()),
            _ => None,
        })
        .collect()
}

fn check_payload_limits(value: &HostValue, limits: &ValueLimits, depth: usize) {
    match value {
        HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => {}
        HostValue::Float(number) => assert!(number.is_finite()),
        HostValue::String(text) => assert!(
            text.len() <= limits.max_string_bytes,
            "string payload {} exceeded {} bytes",
            text.len(),
            limits.max_string_bytes
        ),
        HostValue::Array(values) => {
            assert!(depth < limits.max_depth);
            assert!(values.len() <= limits.max_items);
            for value in values {
                check_payload_limits(value, limits, depth + 1);
            }
        }
        HostValue::Map(map) => {
            assert!(depth < limits.max_depth);
            assert!(map.len() <= limits.max_items);
            for (key, value) in map {
                assert!(
                    key.len() <= limits.max_string_bytes,
                    "map key {key} exceeded {} bytes",
                    limits.max_string_bytes
                );
                check_payload_limits(value, limits, depth + 1);
            }
        }
    }
}

#[test]
fn streaming_chunks_are_ordered_live_and_match_the_non_streaming_response() {
    let gate = ScriptedGate::new();
    let generator = Arc::new(
        StreamingGenerator::new(Some(Ok(rich_stream_script())), Ok(tool_response()))
            .with_pause(2, gate.clone()),
    );
    let runtime = Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>));
    let instance = start_app(&runtime, "lua.model.stream.parity", RUN_APP_SOURCE);
    let handle = expect_ok(
        runtime.start_run(&instance, "run", run_input()),
        "start streaming run",
    );
    let run_id = handle.id().clone();
    let mut live = subscribe(&runtime, &run_id);

    let running = expect_event(block_on(live.next_event()), "running event");
    assert_eq!(running.sequence(), RunEventSequence::FIRST);
    assert_eq!(running.kind(), &RunEventKind::State(RunState::Running));

    let start = expect_event(block_on(live.next_event()), "start chunk");
    assert_eq!(start.sequence().get(), 2);
    let start_chunk = chunk(&start, ModelStreamLabel::Start.as_str());
    let start_payload = payload_map(start_chunk);
    assert_eq!(
        start_payload.get("request_id"),
        Some(&HostValue::String("req-1".to_owned()))
    );
    assert_eq!(
        start_payload.get("response_id"),
        Some(&HostValue::String("resp-1".to_owned()))
    );

    let first_text = expect_event(block_on(live.next_event()), "first text chunk");
    assert_eq!(first_text.sequence().get(), 3);
    assert_eq!(
        payload_string(chunk(&first_text, ModelStreamLabel::Text.as_str())),
        "hel"
    );
    assert!(
        runtime.is_run_active(&run_id),
        "the first live chunks must arrive while the run is still active"
    );
    assert_eq!(generator.stream_calls(), 1);
    assert_eq!(generator.generate_calls(), 0);

    gate.open();
    let outcome = expect_ok(block_on(handle.wait()), "waiting for streaming run");
    assert_eq!(outcome.run(), &run_id);
    assert!(!runtime.is_run_active(&run_id));
    let streamed_value = outcome.value().clone();
    assert_eq!(
        streamed_value.get("text"),
        Some(&HostValue::String("hello".to_owned()))
    );
    assert_eq!(
        streamed_value.get("model"),
        Some(&HostValue::String("scripted/model".to_owned()))
    );
    assert_eq!(
        streamed_value.get("finish"),
        Some(&HostValue::String("tool_calls".to_owned()))
    );
    let calls = match streamed_value.get("calls").and_then(HostValue::as_array) {
        Some(calls) => calls,
        None => panic!("the Lua response lost its tool calls: {streamed_value:?}"),
    };
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].get("id"),
        Some(&HostValue::String("call_1".to_owned()))
    );
    assert_eq!(
        calls[0].get("name"),
        Some(&HostValue::String("search".to_owned()))
    );
    assert_eq!(
        calls[0].get("args"),
        Some(&HostValue::map([(
            "q".to_owned(),
            HostValue::String("x".to_owned())
        )]))
    );

    let mut everything = vec![running, start, first_text];
    loop {
        match block_on(live.next_event()) {
            RunEventStreamOutcome::Event(event) => everything.push(event),
            RunEventStreamOutcome::Closed => break,
            other => panic!("unexpected live outcome: {other:?}"),
        }
    }
    assert_contiguous(&everything, "streamed run events");
    assert_eq!(everything.len(), 10);
    assert_eq!(everything[3].sequence().get(), 4);
    assert_eq!(
        payload_string(chunk(&everything[3], ModelStreamLabel::Reasoning.as_str())),
        "think"
    );
    let first_call = payload_map(chunk(&everything[4], ModelStreamLabel::ToolCall.as_str()));
    assert_eq!(first_call.get("index"), Some(&HostValue::Integer(2)));
    assert_eq!(
        first_call.get("id"),
        Some(&HostValue::String("call_1".to_owned()))
    );
    assert_eq!(
        first_call.get("name"),
        Some(&HostValue::String("search".to_owned()))
    );
    assert_eq!(
        first_call.get("args"),
        Some(&HostValue::String("{\"q\":".to_owned()))
    );
    let second_call = payload_map(chunk(&everything[5], ModelStreamLabel::ToolCall.as_str()));
    assert_eq!(second_call.get("index"), Some(&HostValue::Integer(2)));
    assert_eq!(
        second_call.get("args"),
        Some(&HostValue::String("\"x\"}".to_owned()))
    );
    assert_eq!(second_call.get("id"), None);
    assert_eq!(
        chunk(&everything[6], ModelStreamLabel::PartEnd.as_str()).payload(),
        &HostValue::Integer(0)
    );
    let usage = payload_map(chunk(&everything[7], ModelStreamLabel::Usage.as_str()));
    assert_eq!(usage.get("input_tokens"), Some(&HostValue::Integer(2)));
    assert_eq!(usage.get("output_tokens"), Some(&HostValue::Integer(3)));
    assert_eq!(
        payload_string(chunk(&everything[8], ModelStreamLabel::End.as_str())),
        "tool_calls"
    );
    assert_eq!(everything[9].sequence().get(), 10);
    assert_eq!(
        everything[9].kind(),
        &RunEventKind::State(RunState::Completed)
    );

    let entries = run_durable_events(&runtime, &instance, &run_id);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.kind().as_str())
            .collect::<Vec<_>>(),
        vec!["run_status_change", "run_status_change"],
        "model stream chunks must never become durable EventLog entries"
    );
    assert_eq!(
        durable_states(&entries),
        vec![RunState::Running, RunState::Completed]
    );

    let app = match runtime.app_runtime(&instance) {
        Some(app) => app,
        None => panic!("the app instance has no active Lua runtime"),
    };
    let plugin = app.plugin_id().as_str().to_owned();
    let context = CallContext::new()
        .with_app("lua.model.stream.parity")
        .with_instance(instance.as_str())
        .with_plugin(plugin.as_str());
    let direct = expect_ok(
        block_on(app.invoke_command("run", run_input(), &context)),
        "direct non-streaming generate",
    );
    assert_eq!(
        direct, streamed_value,
        "the streaming path must return the same Lua response as non-streaming generate"
    );
    assert_eq!(generator.generate_calls(), 1);
    assert_eq!(generator.stream_calls(), 1);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn calls_outside_an_active_run_use_non_streaming_generate_and_emit_no_chunks() {
    let generator = Arc::new(StreamingGenerator::new(
        Some(Ok((
            vec![Ok(StreamEvent::Text {
                index: 0,
                text: "streamed answer".to_owned(),
            })],
            Ok(text_response("streamed answer", FinishReason::Stop)),
        ))),
        Ok(text_response("whole answer", FinishReason::Stop)),
    ));
    let runtime = Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>));
    let instance = start_app(&runtime, "lua.model.stream.outside", RUN_APP_SOURCE);

    let completed = expect_ok(
        runtime.start_run(&instance, "ready", HostValue::Null),
        "start ready run",
    );
    let completed_run = completed.id().clone();
    expect_ok(block_on(completed.wait()), "wait ready run");
    let before = replay_until_closed(&mut subscribe(&runtime, &completed_run));
    assert_eq!(
        before
            .iter()
            .map(|event| event.kind().clone())
            .collect::<Vec<_>>(),
        vec![
            RunEventKind::State(RunState::Running),
            RunEventKind::State(RunState::Completed),
        ]
    );

    let app = match runtime.app_runtime(&instance) {
        Some(app) => app,
        None => panic!("the app instance has no active Lua runtime"),
    };
    let plugin = app.plugin_id().as_str().to_owned();
    let context = CallContext::new()
        .with_app("lua.model.stream.outside")
        .with_instance(instance.as_str())
        .with_plugin(plugin.as_str());
    let without_run = expect_ok(
        block_on(app.invoke_command("run", run_input(), &context)),
        "generate without a run identity",
    );
    assert_eq!(
        without_run.get("text"),
        Some(&HostValue::String("whole answer".to_owned()))
    );
    assert_eq!(generator.generate_calls(), 1);
    assert_eq!(generator.stream_calls(), 0);

    let stale = context.clone().with_run(completed_run.as_str());
    let with_inactive_run = expect_ok(
        block_on(app.invoke_command("run", run_input(), &stale)),
        "generate with an inactive run identity",
    );
    assert_eq!(with_inactive_run, without_run);
    assert_eq!(generator.generate_calls(), 2);
    assert_eq!(generator.stream_calls(), 0);

    let after = replay_until_closed(&mut subscribe(&runtime, &completed_run));
    assert_eq!(after, before, "no chunks may target an inactive run");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn unsupported_streaming_falls_back_to_non_streaming_without_chunks() {
    let generator = Arc::new(StreamingGenerator::new(
        None,
        Ok(text_response("fallback answer", FinishReason::Stop)),
    ));
    let runtime = Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>));
    let instance = start_app(&runtime, "lua.model.stream.fallback", RUN_APP_SOURCE);
    let handle = expect_ok(
        runtime.start_run(&instance, "run", run_input()),
        "start fallback run",
    );
    let run_id = handle.id().clone();
    let outcome = expect_ok(block_on(handle.wait()), "waiting for fallback run");
    assert_eq!(
        outcome.value().get("text"),
        Some(&HostValue::String("fallback answer".to_owned()))
    );
    assert_eq!(generator.stream_calls(), 1);
    assert_eq!(generator.generate_calls(), 1);

    let events = replay_until_closed(&mut subscribe(&runtime, &run_id));
    assert_eq!(
        events
            .iter()
            .map(|event| event.kind().clone())
            .collect::<Vec<_>>(),
        vec![
            RunEventKind::State(RunState::Running),
            RunEventKind::State(RunState::Completed),
        ],
        "unsupported streaming fallback must not fabricate run chunks"
    );
    let entries = run_durable_events(&runtime, &instance, &run_id);
    assert_eq!(
        durable_states(&entries),
        vec![RunState::Running, RunState::Completed]
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn a_non_stream_start_error_keeps_structured_provider_failure_without_fallback() {
    let generator = Arc::new(StreamingGenerator::new(
        Some(Err(Error::new(ErrorKind::Unavailable, "upstream down"))),
        Ok(text_response("must not fall back", FinishReason::Stop)),
    ));
    let runtime = Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>));
    let instance = start_app(&runtime, "lua.model.stream.start_error", RUN_APP_SOURCE);
    let handle = expect_ok(
        runtime.start_run(&instance, "run", run_input()),
        "start failing stream run",
    );
    let run_id = handle.id().clone();
    let error = expect_err(block_on(handle.wait()), "waiting for failing stream run");
    assert_eq!(error.code(), RuntimeErrorCode::LuaFailed);
    assert!(
        error.message().contains("the model provider failed")
            && error.message().contains("upstream down"),
        "the structured provider failure was lost: {}",
        error.message()
    );
    assert_eq!(generator.stream_calls(), 1);
    assert_eq!(
        generator.generate_calls(),
        0,
        "a non-Unsupported stream failure must not fall back to generate"
    );

    let events = replay_until_closed(&mut subscribe(&runtime, &run_id));
    assert_eq!(
        events
            .iter()
            .map(|event| event.kind().clone())
            .collect::<Vec<_>>(),
        vec![
            RunEventKind::State(RunState::Running),
            RunEventKind::State(RunState::Failed),
        ]
    );
    let entries = run_durable_events(&runtime, &instance, &run_id);
    assert_eq!(
        durable_states(&entries),
        vec![RunState::Running, RunState::Failed]
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn a_mid_stream_error_publishes_partial_chunks_then_fails_the_run() {
    let (close_tx, close_rx) = channel();
    let generator = StreamingGenerator::new(
        Some(Ok((
            vec![
                Ok(StreamEvent::Start {
                    request_id: None,
                    response_id: None,
                }),
                Ok(StreamEvent::Text {
                    index: 0,
                    text: "par".to_owned(),
                }),
                Err(Error::new(ErrorKind::Truncated, "stream broke")),
            ],
            Ok(text_response("unused", FinishReason::Stop)),
        ))),
        Ok(text_response("unused", FinishReason::Stop)),
    )
    .with_close_signal(close_tx);
    let closed = generator.closed_flag();
    let generator = Arc::new(generator);
    let runtime = Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>));
    let instance = start_app(&runtime, "lua.model.stream.mid_error", RUN_APP_SOURCE);
    let handle = expect_ok(
        runtime.start_run(&instance, "run", run_input()),
        "start mid-stream failure run",
    );
    let run_id = handle.id().clone();
    let error = expect_err(block_on(handle.wait()), "waiting for mid-stream failure");
    assert_eq!(error.code(), RuntimeErrorCode::LuaFailed);
    assert!(
        error.message().contains("the model provider failed")
            && error.message().contains("stream broke"),
        "the stream error was lost: {}",
        error.message()
    );
    assert_eq!(generator.stream_calls(), 1);
    assert_eq!(generator.generate_calls(), 0);
    wait_signal(&close_rx, "provider stream close after mid-stream error");
    assert!(closed.load(Ordering::SeqCst));

    let events = replay_until_closed(&mut subscribe(&runtime, &run_id));
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].kind(), &RunEventKind::State(RunState::Running));
    assert_eq!(
        chunk(&events[1], ModelStreamLabel::Start.as_str()).payload(),
        &HostValue::Map(BTreeMap::new())
    );
    assert_eq!(
        payload_string(chunk(&events[2], ModelStreamLabel::Text.as_str())),
        "par"
    );
    assert_eq!(events[3].kind(), &RunEventKind::State(RunState::Failed));
    let entries = run_durable_events(&runtime, &instance, &run_id);
    assert_eq!(
        durable_states(&entries),
        vec![RunState::Running, RunState::Failed]
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn a_stream_result_error_keeps_provider_failure_after_chunks() {
    let generator = Arc::new(StreamingGenerator::new(
        Some(Ok((
            vec![Ok(StreamEvent::Text {
                index: 0,
                text: "ok".to_owned(),
            })],
            Err(Error::new(ErrorKind::Unusable, "bad final totals")),
        ))),
        Ok(text_response("unused", FinishReason::Stop)),
    ));
    let runtime = Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>));
    let instance = start_app(&runtime, "lua.model.stream.result_error", RUN_APP_SOURCE);
    let handle = expect_ok(
        runtime.start_run(&instance, "run", run_input()),
        "start result failure run",
    );
    let run_id = handle.id().clone();
    let error = expect_err(block_on(handle.wait()), "waiting for result failure");
    assert_eq!(error.code(), RuntimeErrorCode::LuaFailed);
    assert!(
        error.message().contains("the model provider failed")
            && error.message().contains("bad final totals"),
        "the stream result error was lost: {}",
        error.message()
    );
    assert_eq!(generator.stream_calls(), 1);
    assert_eq!(generator.generate_calls(), 0);

    let events = replay_until_closed(&mut subscribe(&runtime, &run_id));
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].kind(), &RunEventKind::State(RunState::Running));
    assert_eq!(
        payload_string(chunk(&events[1], ModelStreamLabel::Text.as_str())),
        "ok"
    );
    assert_eq!(events[2].kind(), &RunEventKind::State(RunState::Failed));
    let entries = run_durable_events(&runtime, &instance, &run_id);
    assert_eq!(
        durable_states(&entries),
        vec![RunState::Running, RunState::Failed]
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn cancelling_a_gated_model_stream_closes_it_and_discards_late_chunks() {
    let gate = ScriptedGate::new();
    let (close_tx, close_rx) = channel();
    let generator = StreamingGenerator::new(
        Some(Ok(gate_script("hello"))),
        Ok(text_response("unused", FinishReason::Stop)),
    )
    .with_pause(2, gate.clone())
    .with_close_signal(close_tx);
    let closed = generator.closed_flag();
    let generator = Arc::new(generator);
    let runtime = Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>));
    let instance = start_app(&runtime, "lua.model.stream.cancel", RUN_APP_SOURCE);
    let handle = expect_ok(
        runtime.start_run(&instance, "run", run_input()),
        "start cancellable streaming run",
    );
    let run_id = handle.id().clone();
    let mut live = subscribe(&runtime, &run_id);

    let running = expect_event(block_on(live.next_event()), "running event");
    assert_eq!(running.sequence(), RunEventSequence::FIRST);
    let start = expect_event(block_on(live.next_event()), "start chunk");
    assert_eq!(start.sequence().get(), 2);
    let first_text = expect_event(block_on(live.next_event()), "first text chunk");
    assert_eq!(
        payload_string(chunk(&first_text, ModelStreamLabel::Text.as_str())),
        "hel"
    );
    assert!(runtime.is_run_active(&run_id));

    assert!(runtime.cancel_run(&run_id), "the run must still be active");
    let cancelling = expect_event(block_on(live.next_event()), "cancelling event");
    assert_eq!(cancelling.sequence().get(), 4);
    assert_eq!(
        cancelling.kind(),
        &RunEventKind::State(RunState::Cancelling)
    );
    let error = expect_err(block_on(handle.wait()), "waiting for cancelled run");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    wait_signal(&close_rx, "provider stream close after cancellation");
    assert!(closed.load(Ordering::SeqCst));
    gate.open();

    let cancelled = expect_event(block_on(live.next_event()), "cancelled event");
    assert_eq!(cancelled.sequence().get(), 5);
    assert_eq!(cancelled.kind(), &RunEventKind::State(RunState::Cancelled));
    expect_closed(block_on(live.next_event()), "closed after cancellation");

    let replayed = replay_until_closed(&mut subscribe(&runtime, &run_id));
    assert_eq!(replayed.len(), 5);
    assert_eq!(replayed[0].kind(), &RunEventKind::State(RunState::Running));
    assert_eq!(
        chunk(&replayed[1], ModelStreamLabel::Start.as_str()).payload(),
        &HostValue::Map(BTreeMap::new())
    );
    assert_eq!(
        payload_string(chunk(&replayed[2], ModelStreamLabel::Text.as_str())),
        "hel"
    );
    assert_eq!(
        replayed[3].kind(),
        &RunEventKind::State(RunState::Cancelling)
    );
    assert_eq!(
        replayed[4].kind(),
        &RunEventKind::State(RunState::Cancelled)
    );
    assert_no_chunks_after_cancelling(&replayed);

    let next = expect_ok(
        runtime.start_run(&instance, "run", run_input()),
        "start follow-up streaming run",
    );
    let next_outcome = expect_ok(block_on(next.wait()), "waiting for follow-up run");
    assert_eq!(
        next_outcome.value().get("text"),
        Some(&HostValue::String("hello".to_owned()))
    );
    assert_eq!(generator.stream_calls(), 2);
    let still_replayed = replay_until_closed(&mut subscribe(&runtime, &run_id));
    assert_eq!(
        still_replayed, replayed,
        "late gate release must not append chunks to the cancelled run"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn stopping_an_app_during_a_gated_model_stream_cancels_and_closes_it() {
    let gate = ScriptedGate::new();
    let (close_tx, close_rx) = channel();
    let generator = StreamingGenerator::new(
        Some(Ok(gate_script("hello"))),
        Ok(text_response("unused", FinishReason::Stop)),
    )
    .with_pause(2, gate.clone())
    .with_close_signal(close_tx);
    let closed = generator.closed_flag();
    let generator = Arc::new(generator);
    let runtime = Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>));
    let instance = start_app(&runtime, "lua.model.stream.stop", RUN_APP_SOURCE);
    let handle = expect_ok(
        runtime.start_run(&instance, "run", run_input()),
        "start stopping streaming run",
    );
    let run_id = handle.id().clone();
    let mut live = subscribe(&runtime, &run_id);
    let running = expect_event(block_on(live.next_event()), "running event");
    assert_eq!(running.sequence(), RunEventSequence::FIRST);
    let start = expect_event(block_on(live.next_event()), "start chunk");
    assert_eq!(start.sequence().get(), 2);
    let first_text = expect_event(block_on(live.next_event()), "first text chunk");
    assert_eq!(
        payload_string(chunk(&first_text, ModelStreamLabel::Text.as_str())),
        "hel"
    );

    let report = expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
    assert!(report.scope_closed());
    let cancelling = expect_event(block_on(live.next_event()), "cancelling on stop");
    assert_eq!(cancelling.sequence().get(), 4);
    assert_eq!(
        cancelling.kind(),
        &RunEventKind::State(RunState::Cancelling)
    );
    let error = expect_err(block_on(handle.wait()), "waiting after stop_app");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    wait_signal(&close_rx, "provider stream close after stop_app");
    assert!(closed.load(Ordering::SeqCst));
    gate.open();
    let cancelled = expect_event(block_on(live.next_event()), "cancelled on stop");
    assert_eq!(cancelled.sequence().get(), 5);
    assert_eq!(cancelled.kind(), &RunEventKind::State(RunState::Cancelled));
    expect_closed(block_on(live.next_event()), "closed after stop");

    let replayed = replay_until_closed(&mut subscribe(&runtime, &run_id));
    assert_eq!(replayed.len(), 5);
    assert_no_chunks_after_cancelling(&replayed);
    let entries = run_durable_events(&runtime, &instance, &run_id);
    assert_eq!(
        durable_states(&entries),
        vec![RunState::Running, RunState::Cancelling, RunState::Cancelled]
    );
}

#[test]
fn subscriber_lag_does_not_block_model_streaming() {
    let gate = ScriptedGate::new();
    let chunk_count = Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY + 8;
    let mut events = Vec::new();
    let mut response_text = String::new();
    for index in 0..chunk_count {
        let text = format!("{}", index % 10);
        response_text.push_str(&text);
        events.push(Ok(StreamEvent::Text { index: 0, text }));
    }
    events.push(Ok(StreamEvent::End {
        finish: FinishReason::Stop,
    }));
    let generator = Arc::new(
        StreamingGenerator::new(
            Some(Ok((
                events,
                Ok(text_response(&response_text, FinishReason::Stop)),
            ))),
            Ok(text_response("unused", FinishReason::Stop)),
        )
        .with_pause(0, gate.clone()),
    );
    let runtime = Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>));
    let instance = start_app(&runtime, "lua.model.stream.lag", RUN_APP_SOURCE);
    let handle = expect_ok(
        runtime.start_run(&instance, "run", run_input()),
        "start lagging run",
    );
    let run_id = handle.id().clone();
    let mut slow = subscribe(&runtime, &run_id);

    gate.open();
    let (result_tx, result_rx) = channel();
    let waiter = thread::spawn(move || {
        let result = block_on(handle.wait());
        let _sent = result_tx.send(result);
    });
    let outcome = match result_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => panic!("the lagging run failed: {error}"),
        Err(RecvTimeoutError::Timeout) => {
            panic!("a slow subscriber blocked model streaming generation")
        }
        Err(RecvTimeoutError::Disconnected) => panic!("the run waiter dropped its result"),
    };
    match waiter.join() {
        Ok(()) => {}
        Err(_) => panic!("the lagging run waiter panicked"),
    }
    assert_eq!(
        outcome.value().get("text"),
        Some(&HostValue::String(response_text))
    );

    let capacity = Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY as u64;
    let total = chunk_count as u64 + 3;
    assert!(total > capacity);
    let (skipped, resume_from) = expect_lagged(block_on(slow.next_event()), "slow lag");
    assert_eq!(skipped, total - capacity);
    assert_eq!(resume_from.get(), total - capacity + 1);
    let mut retained = Vec::new();
    for _ in 0..capacity {
        retained.push(expect_event(block_on(slow.next_event()), "retained event"));
    }
    assert_eq!(
        retained
            .iter()
            .map(|event| event.sequence().get())
            .collect::<Vec<_>>(),
        ((total - capacity + 1)..=total).collect::<Vec<_>>()
    );
    assert_eq!(
        retained.last().map(|event| event.kind().clone()),
        Some(RunEventKind::State(RunState::Completed)),
        "the terminal event is retained as the final bounded event"
    );
    expect_closed(block_on(slow.next_event()), "closed stream");
    let entries = run_durable_events(&runtime, &instance, &run_id);
    assert_eq!(entries.len(), 2, "durable log holds only run status facts");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn model_stream_chunks_respect_configured_value_limits() {
    let limits = ValueLimits::new(2, 4, 12);
    let long_text = "abcdefghijklmnopqrstuvwxyz".to_owned();
    let long_reasoning = "思考内容与更多推理".to_owned();
    let long_args = "{\"path\":\"/tmp/xyz\"}".to_owned();
    let generator = Arc::new(StreamingGenerator::new(
        Some(Ok((
            vec![
                Ok(StreamEvent::Start {
                    request_id: Some("request-identifier-long".to_owned()),
                    response_id: Some("response-identifier-long".to_owned()),
                }),
                Ok(StreamEvent::Text {
                    index: 0,
                    text: long_text.clone(),
                }),
                Ok(StreamEvent::Reasoning {
                    index: 1,
                    text: long_reasoning.clone(),
                    signature: None,
                    id: None,
                    source: None,
                }),
                Ok(StreamEvent::ToolCall {
                    index: 0,
                    id: Some("call-identifier-long".to_owned()),
                    name: Some("search".to_owned()),
                    args: long_args.clone(),
                }),
                Ok(StreamEvent::PartEnd { index: 0 }),
                Ok(StreamEvent::End {
                    finish: FinishReason::Stop,
                }),
            ],
            Ok(text_response("ok", FinishReason::Stop)),
        ))),
        Ok(text_response("ok", FinishReason::Stop)),
    ));
    let runtime = match Runtime::with_lua_limits(
        Provider::new(Arc::clone(&generator) as Arc<dyn Generator>),
        RealmLimits {
            value_limits: limits,
            ..RealmLimits::default()
        },
    ) {
        Ok(runtime) => runtime,
        Err(error) => panic!("bounded runtime could not start: {error}"),
    };
    let instance = start_app(&runtime, "lua.model.stream.limits", BOUNDED_APP_SOURCE);
    let handle = expect_ok(
        runtime.start_run(&instance, "run", HostValue::Null),
        "start bounded streaming run",
    );
    let run_id = handle.id().clone();
    let outcome = expect_ok(block_on(handle.wait()), "waiting for bounded run");
    assert_eq!(outcome.value().get("ok"), Some(&HostValue::Bool(true)));

    let events = replay_until_closed(&mut subscribe(&runtime, &run_id));
    let closed_labels: Vec<&str> = [
        ModelStreamLabel::Start,
        ModelStreamLabel::Text,
        ModelStreamLabel::Reasoning,
        ModelStreamLabel::ToolCall,
        ModelStreamLabel::PartEnd,
        ModelStreamLabel::End,
    ]
    .into_iter()
    .map(ModelStreamLabel::as_str)
    .collect();
    let mut text_fragments = String::new();
    let mut reasoning_fragments = String::new();
    let mut args_fragments = String::new();
    let mut text_chunks = 0usize;
    let mut reasoning_chunks = 0usize;
    let mut tool_chunks = 0usize;
    for event in &events {
        match event.kind() {
            RunEventKind::StreamChunk(chunk) => {
                assert!(closed_labels.contains(&chunk.stream()));
                check_payload_limits(chunk.payload(), &limits, 0);
                match chunk.stream() {
                    "start" => {
                        let payload = payload_map(chunk);
                        for key in ["request_id", "response_id"] {
                            let value = match payload.get(key).and_then(HostValue::as_str) {
                                Some(value) => value,
                                None => panic!("start chunk lost {key}: {payload:?}"),
                            };
                            assert!(value.len() <= limits.max_string_bytes);
                        }
                    }
                    "text" => {
                        text_chunks += 1;
                        text_fragments.push_str(payload_string(chunk));
                    }
                    "reasoning" => {
                        reasoning_chunks += 1;
                        reasoning_fragments.push_str(payload_string(chunk));
                    }
                    "tool_call" => {
                        tool_chunks += 1;
                        let payload = payload_map(chunk);
                        assert_eq!(payload.get("index"), Some(&HostValue::Integer(0)));
                        let id = match payload.get("id").and_then(HostValue::as_str) {
                            Some(id) => id,
                            None => panic!("tool call chunk lost its clipped id: {payload:?}"),
                        };
                        assert!(id.len() <= limits.max_string_bytes);
                        assert_eq!(
                            payload.get("name"),
                            Some(&HostValue::String("search".to_owned()))
                        );
                        let args = match payload.get("args").and_then(HostValue::as_str) {
                            Some(args) => args,
                            None => panic!("tool call chunk lost args: {payload:?}"),
                        };
                        args_fragments.push_str(args);
                    }
                    "part_end" => {
                        assert_eq!(chunk.payload(), &HostValue::Integer(0));
                    }
                    "end" => {
                        assert_eq!(
                            payload_string(chunk),
                            "stop",
                            "the stop reason must remain readable"
                        );
                    }
                    other => panic!("unexpected model stream label {other}"),
                }
            }
            RunEventKind::State(RunState::Running) => {}
            RunEventKind::State(RunState::Completed) => {}
            other => panic!("unexpected bounded run event: {other:?}"),
        }
    }
    assert!(text_chunks > 1, "long text must be split across chunks");
    assert!(
        reasoning_chunks > 1,
        "long reasoning must be split across chunks"
    );
    assert!(tool_chunks > 1, "long tool arguments must be split");
    assert_eq!(text_fragments, long_text);
    assert_eq!(reasoning_fragments, long_reasoning);
    assert_eq!(args_fragments, long_args);
    assert_eq!(
        events.last().map(|event| event.kind().clone()),
        Some(RunEventKind::State(RunState::Completed))
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}
