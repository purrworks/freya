//! Durable `eventlog/v1` runtime service and lifecycle integration tests.
//!
//! These tests drive the public `RuntimeHandle` event log API with real app
//! instances. They assert ordered and cursor-bounded reads, metadata and
//! stream listing, concurrent append serialization, closed-vocabulary and
//! payload validation, instance liveness revocation, quota behavior and
//! file-backed persistence across stop and runtime recreation.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard};
use std::thread;

use freya_runtime::{
    AppInstanceId, EventLogCodec, EventLogEntry, EventLogJsonCodec, EventLogKind, EventLogLimits,
    EventLogService, EventLogVersion, EventSequence, EventStreamId, HostValue, LuaPackage,
    MessageEvent, PackageSource, Runtime, RuntimeError, RuntimeErrorCode, ToolCallEvent,
    UserInputEvent, ValueLimits,
};

const APP_SOURCE: &str = r#"
freya.app.command("ready", function()
    return { ready = true }
end)
"#;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_code<T>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
    context: &str,
) -> RuntimeError {
    let error = match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    };
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(
        !error.message().is_empty(),
        "{context}: error message must not be empty"
    );
    error
}

fn start_app(runtime: &Runtime, name: &str) -> AppInstanceId {
    let app = LuaPackage::new(name, "1.0.0").with_source(PackageSource::inline(
        APP_SOURCE,
        "@freya.eventlog.test/init.lua",
    ));
    common::expect_ok(common::block_on(runtime.start_app(app, Vec::new())))
}

fn stream(value: &str) -> EventStreamId {
    expect_ok(EventStreamId::new(value), "valid event stream id")
}

fn sequence(value: u64) -> EventSequence {
    match EventSequence::new(value) {
        Some(sequence) => sequence,
        None => panic!("test sequence must be non-zero"),
    }
}

fn message(text: &str) -> EventLogKind {
    EventLogKind::Message(MessageEvent::new(HostValue::String(text.to_owned())))
}

fn user_input(text: &str) -> EventLogKind {
    EventLogKind::UserInput(UserInputEvent::new(HostValue::String(text.to_owned())))
}

fn tool_call(call_id: &str, tool: &str) -> EventLogKind {
    let event = expect_ok(
        ToolCallEvent::new(call_id, tool, HostValue::Null),
        "valid tool call",
    );
    EventLogKind::ToolCall(event)
}

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-eventlog-contract-{label}-{}-{counter}",
            std::process::id()
        ));
        match fs::create_dir_all(&path) {
            Ok(()) => Self { path },
            Err(error) => panic!("cannot create temp root `{}`: {error}", path.display()),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn runtime_event_log_orders_entries_cursors_metadata_and_revokes_stopped_appends() {
    let runtime = Runtime::without_provider();
    let instance = start_app(&runtime, "lua.eventlog.first");
    let alpha = stream("alpha");
    let beta = stream("beta");

    let first = expect_ok(
        runtime.append_event(&instance, &alpha, message("hello")),
        "append message",
    );
    let second = expect_ok(
        runtime.append_event(&instance, &alpha, tool_call("call-1", "search")),
        "append tool call",
    );
    let third = expect_ok(
        runtime.append_event(&instance, &beta, user_input("focus")),
        "append beta input",
    );
    assert_eq!(first.version(), EventLogVersion::V1);
    assert_eq!(first.instance_id(), &instance);
    assert_eq!(first.stream_id(), &alpha);
    assert_eq!(first.sequence(), EventSequence::FIRST);
    assert_eq!(second.sequence(), sequence(2));
    assert_eq!(third.sequence(), EventSequence::FIRST);
    assert!(first.event_id() < second.event_id());
    assert!(second.event_id() < third.event_id());

    let all = expect_ok(
        runtime.read_events(&instance, &alpha, None, 8),
        "read alpha",
    );
    assert_eq!(all, vec![first.clone(), second.clone()]);
    let first_page = expect_ok(
        runtime.read_events(&instance, &alpha, None, 1),
        "first page",
    );
    assert_eq!(first_page, vec![first.clone()]);
    let after_first = expect_ok(
        runtime.read_events(&instance, &alpha, Some(first.sequence()), 8),
        "read after first",
    );
    assert_eq!(after_first, vec![second.clone()]);
    let after_latest = expect_ok(
        runtime.read_events(&instance, &alpha, Some(second.sequence()), 8),
        "read after latest",
    );
    assert!(after_latest.is_empty());
    let missing = expect_ok(
        runtime.read_events(&instance, &stream("missing"), None, 8),
        "read missing",
    );
    assert!(missing.is_empty());
    expect_code(
        runtime.read_events(&instance, &alpha, None, 0),
        RuntimeErrorCode::InvalidArgument,
        "zero read limit",
    );
    expect_code(
        runtime.read_events(
            &instance,
            &alpha,
            None,
            EventLogLimits::DEFAULT_MAX_READ_ENTRIES + 1,
        ),
        RuntimeErrorCode::InvalidArgument,
        "unbounded read limit",
    );

    assert_eq!(
        runtime.latest_event_sequence(&instance, &alpha),
        Some(second.sequence())
    );
    assert_eq!(
        runtime.latest_event_sequence(&instance, &stream("missing")),
        None
    );
    let metadata = match runtime.event_stream_metadata(&instance, &alpha) {
        Some(metadata) => metadata,
        None => panic!("alpha metadata must exist"),
    };
    assert_eq!(metadata.instance_id(), &instance);
    assert_eq!(metadata.stream_id(), &alpha);
    assert_eq!(metadata.entry_count(), 2);
    assert_eq!(metadata.latest_sequence(), Some(second.sequence()));
    assert_eq!(metadata.latest_event_id(), Some(second.event_id()));
    assert!(runtime
        .event_stream_metadata(&instance, &stream("missing"))
        .is_none());
    let streams = runtime.list_event_streams(&instance);
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0].stream_id(), &alpha);
    assert_eq!(streams[1].stream_id(), &beta);

    expect_code(
        runtime.append_event(
            &instance,
            &alpha,
            EventLogKind::Message(MessageEvent::new(HostValue::Float(f64::NAN))),
        ),
        RuntimeErrorCode::EventLogInvalid,
        "non-finite payload",
    );
    assert_eq!(
        runtime.latest_event_sequence(&instance, &alpha),
        Some(second.sequence())
    );

    common::expect_ok(common::block_on(runtime.stop_app(&instance)));
    expect_code(
        runtime.append_event(&instance, &alpha, message("after stop")),
        RuntimeErrorCode::InstanceNotFound,
        "append from stopped instance",
    );
    let persisted = expect_ok(
        runtime.read_events(&instance, &alpha, None, 8),
        "persisted read after stop",
    );
    assert_eq!(persisted, vec![first, second]);
    assert_eq!(runtime.list_event_streams(&instance).len(), 2);
}

#[test]
fn runtime_event_log_serializes_concurrent_appends_into_contiguous_sequences() {
    let runtime = Runtime::without_provider();
    let instance = start_app(&runtime, "lua.eventlog.concurrent");
    let stream_id = stream("concurrent");
    let handle = runtime.handle();
    let barrier = Arc::new(Barrier::new(4));
    let results: Mutex<Vec<EventLogEntry>> = Mutex::new(Vec::new());
    thread::scope(|scope| {
        let mut handles = Vec::new();
        for worker in 0..4 {
            let handle = handle.clone();
            let barrier = Arc::clone(&barrier);
            let instance = instance.clone();
            let stream_id = stream_id.clone();
            let results = &results;
            handles.push(scope.spawn(move || {
                let _ = barrier.wait();
                for index in 0..10 {
                    let entry = match handle.append_event(
                        &instance,
                        &stream_id,
                        user_input(&format!("worker-{worker}-{index}")),
                    ) {
                        Ok(entry) => entry,
                        Err(error) => panic!("concurrent append failed: {error}"),
                    };
                    lock(results).push(entry);
                }
            }));
        }
        for handle in handles {
            if handle.join().is_err() {
                panic!("concurrent append worker panicked");
            }
        }
    });
    let collected = lock(&results);
    assert_eq!(collected.len(), 40);
    let mut sequences: Vec<u64> = collected
        .iter()
        .map(|entry| entry.sequence().get())
        .collect();
    sequences.sort_unstable();
    assert_eq!(sequences, (1..=40).collect::<Vec<u64>>());
    let mut ids: Vec<u64> = collected
        .iter()
        .map(|entry| entry.event_id().value())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, (1..=40).collect::<Vec<u64>>());
    drop(collected);

    let entries = expect_ok(
        runtime.read_events(&instance, &stream_id, None, 64),
        "read concurrent entries",
    );
    assert_eq!(entries.len(), 40);
    let mut previous_id = 0u64;
    for (position, entry) in entries.iter().enumerate() {
        assert_eq!(entry.sequence().get(), position as u64 + 1);
        assert!(entry.event_id().value() > previous_id);
        previous_id = entry.event_id().value();
    }
    common::expect_ok(common::block_on(runtime.stop_app(&instance)));
}

#[test]
fn file_backed_runtime_event_log_survives_stop_and_runtime_recreation() {
    let temp = TempRoot::new("runtime-restart");
    let first_instance;
    let alpha = stream("alpha");
    {
        let service = expect_ok(
            EventLogService::open_file(temp.path(), EventLogLimits::default()),
            "open file event log service",
        );
        let runtime = Runtime::without_provider_with_event_log(Arc::new(service));
        first_instance = start_app(&runtime, "lua.eventlog.durable");
        let first = expect_ok(
            runtime.append_event(&first_instance, &alpha, message("one")),
            "first durable append",
        );
        let second = expect_ok(
            runtime.append_event(&first_instance, &alpha, tool_call("call-1", "search")),
            "second durable append",
        );
        assert_eq!(first.sequence(), EventSequence::FIRST);
        assert_eq!(second.sequence().get(), 2);
        common::expect_ok(common::block_on(runtime.stop_app(&first_instance)));
        expect_code(
            runtime.append_event(&first_instance, &alpha, message("stopped")),
            RuntimeErrorCode::InstanceNotFound,
            "append after stop",
        );
        let still_readable = expect_ok(
            runtime.read_events(&first_instance, &alpha, None, 8),
            "read while stopped",
        );
        assert_eq!(still_readable.len(), 2);
    }

    let log_path = temp.path().join("eventlog.v1.jsonl");
    match fs::metadata(&log_path) {
        Ok(metadata) => assert!(metadata.len() > 0, "durable log file must hold records"),
        Err(error) => panic!("durable log file metadata: {error}"),
    }
    let service = expect_ok(
        EventLogService::open_file(temp.path(), EventLogLimits::default()),
        "reopen file event log service",
    );
    let recovered = expect_ok(
        service.read_events(&first_instance, &alpha, None, 8),
        "read recovered events",
    );
    assert_eq!(recovered.len(), 2);
    assert_eq!(recovered[0].event_id().value(), 1);
    assert_eq!(recovered[1].event_id().value(), 2);
    let continued = expect_ok(
        service.append(&first_instance, &alpha, user_input("continued")),
        "continue recovered stream",
    );
    assert_eq!(continued.sequence().get(), 3);
    assert_eq!(continued.event_id().value(), 3);

    let runtime = Runtime::without_provider_with_event_log(Arc::new(service));
    let new_instance = start_app(&runtime, "lua.eventlog.restarted");
    let recovered_via_runtime = expect_ok(
        runtime.read_events(&first_instance, &alpha, None, 8),
        "read old log through recreated runtime",
    );
    assert_eq!(recovered_via_runtime.len(), 3);
    let new_stream = stream("restart");
    let first_new = expect_ok(
        runtime.append_event(&new_instance, &new_stream, message("fresh")),
        "append after recreated runtime",
    );
    assert_eq!(first_new.sequence(), EventSequence::FIRST);
    assert_eq!(first_new.event_id().value(), 4);
    common::expect_ok(common::block_on(runtime.stop_app(&new_instance)));
}

#[test]
fn runtime_event_log_enforces_payload_and_capacity_quotas() {
    let limits = expect_ok(
        EventLogLimits::new(ValueLimits::new(4, 4, 8), 2, 1, 1, 3),
        "small event log limits",
    );
    let service = expect_ok(
        EventLogService::in_memory_with_limits(limits),
        "small event log service",
    );
    let runtime = Runtime::without_provider_with_event_log(Arc::new(service));
    let instance = start_app(&runtime, "lua.eventlog.quota");
    let alpha = stream("alpha");
    let beta = stream("beta");

    expect_code(
        runtime.append_event(&instance, &alpha, message("012345678")),
        RuntimeErrorCode::EventLogInvalid,
        "oversized payload",
    );
    let first = expect_ok(
        runtime.append_event(&instance, &alpha, message("one")),
        "first quota append",
    );
    let second = expect_ok(
        runtime.append_event(&instance, &alpha, message("two")),
        "second quota append",
    );
    expect_code(
        runtime.append_event(&instance, &alpha, message("three")),
        RuntimeErrorCode::EventLogFull,
        "per-stream quota",
    );
    assert_eq!(
        runtime.latest_event_sequence(&instance, &alpha),
        Some(second.sequence())
    );
    let metadata = match runtime.event_stream_metadata(&instance, &alpha) {
        Some(metadata) => metadata,
        None => panic!("alpha metadata must remain"),
    };
    assert_eq!(metadata.entry_count(), 2);
    assert_eq!(metadata.latest_event_id(), Some(second.event_id()));
    expect_code(
        runtime.append_event(&instance, &beta, message("new")),
        RuntimeErrorCode::EventLogFull,
        "stream quota",
    );
    expect_code(
        runtime.read_events(&instance, &alpha, None, 2),
        RuntimeErrorCode::InvalidArgument,
        "read over maximum",
    );
    let page = expect_ok(
        runtime.read_events(&instance, &alpha, None, 1),
        "bounded read page",
    );
    assert_eq!(page, vec![first.clone()]);
    let next = expect_ok(
        runtime.read_events(&instance, &alpha, Some(first.sequence()), 1),
        "cursor read page",
    );
    assert_eq!(next, vec![second]);

    common::expect_ok(common::block_on(runtime.stop_app(&instance)));
    expect_code(
        runtime.append_event(&instance, &alpha, message("stopped")),
        RuntimeErrorCode::InstanceNotFound,
        "stopped append rejected",
    );
    assert_eq!(
        runtime
            .read_events(&instance, &alpha, None, 1)
            .map(|entries| entries.len()),
        Ok(1)
    );
}

#[test]
fn event_log_codec_and_runtime_reject_token_delta_and_transient_kinds() {
    let codec = EventLogJsonCodec::new();
    for kind in [
        "token_delta",
        "delta",
        "stream_chunk",
        "tool_progress",
        "state",
        "run_event",
        "unknown_kind",
    ] {
        let raw = format!(
            "{{\"version\":\"eventlog/v1\",\"event_id\":1,\"instance_id\":\"freya.instance.1\",\"stream_id\":\"alpha\",\"sequence\":1,\"kind\":\"{kind}\",\"payload\":null}}"
        );
        expect_code(
            codec.decode(&raw),
            RuntimeErrorCode::EventLogInvalid,
            "transient or unknown kind must be rejected",
        );
    }

    let runtime = Runtime::without_provider();
    let instance = start_app(&runtime, "lua.eventlog.closed");
    let alpha = stream("alpha");
    let entry = expect_ok(
        runtime.append_event(&instance, &alpha, message("complete fact")),
        "append closed kind",
    );
    let encoded = expect_ok(codec.encode(&entry), "encode closed kind");
    let decoded = expect_ok(codec.decode(&encoded), "decode closed kind");
    assert_eq!(decoded, entry);
    check_generic_kinds();
    common::expect_ok(common::block_on(runtime.stop_app(&instance)));
}

fn check_generic_kinds() {
    let kinds = [
        EventLogKind::Message(MessageEvent::new(HostValue::Null)),
        EventLogKind::UserInput(UserInputEvent::new(HostValue::Null)),
        tool_call("call-1", "search"),
    ];
    for kind in kinds {
        let spelling = kind.as_str();
        for forbidden in ["chat", "agent", "persona", "delta", "chunk", "progress"] {
            assert!(
                !spelling.contains(forbidden),
                "kind `{spelling}` must stay generic"
            );
        }
    }
}
