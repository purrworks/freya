//! Runtime persistence hooks for steer inputs, run status and tool facts.
//!
//! These tests drive the public runtime API and assert that only semantic
//! facts are recorded into the durable `eventlog/v1` service: accepted steer
//! `user_input` entries, exactly-once run status transitions and guarded tool
//! `tool_call` / `tool_result` pairs. Rejected steer requests, denied or
//! invalid tool calls and transient run events never become durable entries.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    AppInstanceId, CapabilityDeclaration, CapabilityGrant, CapabilityRequest, EventLogKind,
    EventLogLimits, EventLogService, HostValue, JobSpec, LuaPackage, PackageSource, RunHandle,
    RunId, RunState, RunSteerRequest, Runtime, RuntimeErrorCode, RuntimeHandle, ValueLimits,
};
use purr_kit::inference::Provider;

use common::block_on;

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{label}: {error}"),
    }
}

fn expect_err<T, E>(result: Result<T, E>) -> E {
    match result {
        Ok(_) => panic!("expected an error, got a successful result"),
        Err(error) => error,
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-persistence-{label}-{}-{counter}",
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

const APP_SOURCE: &str = r#"
freya.app.command("ready", function()
    return { ready = true }
end)
freya.app.command("run_tool", function(input)
    local reply = freya.llm.generate({
        prompt = input.prompt,
        model = "scripted/model"
    })
    local value = freya.tools.invoke("echo", { text = reply.text })
    return { text = reply.text, value = value }
end)
"#;

const TOOL_SOURCE: &str = r#"
freya.context.register_service("lua.persist.tool.service", function()
    return { ready = true }
end)
freya.tools.register({
    name = "echo",
    description = "Echo one validated text field",
    input_schema = {
        type = "object",
        properties = { text = { type = "string" } },
        required = { "text" }
    }
}, function(arguments)
    return { echoed = arguments.text }
end)
freya.tools.register({
    name = "failer",
    description = "Fail with a Lua error",
    input_schema = { type = "object" }
}, function(arguments)
    error("intentional tool failure")
end)
"#;

fn gated_runtime() -> (Runtime, ScriptedGate, Receiver<()>) {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator
            .with_gate(gate.clone())
            .with_entry_signal(entered_tx),
        Err(error) => panic!("the scripted generator could not be built: {error}"),
    };
    (
        Runtime::new(Provider::new(Arc::new(generator))),
        gate,
        entered_rx,
    )
}

fn gated_runtime_with_log(limits: EventLogLimits) -> (Runtime, ScriptedGate, Receiver<()>) {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator
            .with_gate(gate.clone())
            .with_entry_signal(entered_tx),
        Err(error) => panic!("the scripted generator could not be built: {error}"),
    };
    let service = expect_ok(
        EventLogService::in_memory_with_limits(limits),
        "event log service",
    );
    (
        Runtime::with_event_log(Provider::new(Arc::new(generator)), Arc::new(service)),
        gate,
        entered_rx,
    )
}

fn start_app_with(
    runtime: &Runtime,
    id: &str,
    source: &str,
    plugins: Vec<LuaPackage>,
) -> AppInstanceId {
    let package = LuaPackage::new(id, "1.0.0")
        .with_source(PackageSource::inline(source, format!("@{id}/init.lua")));
    expect_ok(block_on(runtime.start_app(package, plugins)), "start_app")
}

fn start_gated_run(
    runtime: &Runtime,
    instance: &AppInstanceId,
    command: &str,
    entered: &Receiver<()>,
) -> RunHandle {
    let input = HostValue::map([("prompt".to_owned(), HostValue::String("go".to_owned()))]);
    let handle = expect_ok(runtime.start_run(instance, command, input), "start_run");
    match entered.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the scripted provider was never entered"),
        Err(RecvTimeoutError::Disconnected) => panic!("the provider entry signal disconnected"),
    }
    handle
}

fn grant_tool_call(runtime: &RuntimeHandle, instance: &AppInstanceId, plugin: &str) {
    let _subject = expect_ok(
        runtime.declare_plugin_capabilities(
            instance,
            plugin,
            CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
        ),
        "declare tool capability",
    );
    let _grant = expect_ok(
        runtime.approve_plugin_capabilities(instance, plugin, [CapabilityGrant::ToolCall]),
        "approve tool capability",
    );
}

fn read_all(
    runtime: &Runtime,
    instance: &AppInstanceId,
    stream: &freya_runtime::EventStreamId,
) -> Vec<freya_runtime::EventLogEntry> {
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let page = expect_ok(
            runtime.read_events(instance, stream, after, 64),
            "read runtime event facts",
        );
        if page.is_empty() {
            break;
        }
        after = page.last().map(freya_runtime::EventLogEntry::sequence);
        all.extend(page);
    }
    all
}

fn status_states(entries: &[freya_runtime::EventLogEntry]) -> Vec<RunState> {
    entries
        .iter()
        .filter_map(|entry| match entry.kind() {
            EventLogKind::RunStatusChange(change) => Some(change.state()),
            _ => None,
        })
        .collect()
}

fn user_inputs(entries: &[freya_runtime::EventLogEntry]) -> Vec<HostValue> {
    entries
        .iter()
        .filter_map(|entry| match entry.kind() {
            EventLogKind::UserInput(input) => Some(input.payload().clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn accepted_steer_inputs_and_run_status_transitions_are_persisted_in_order() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app_with(&runtime, "lua.persist.run", RUN_APP_SOURCE, Vec::new());
    let handle = start_gated_run(&runtime, &instance, "run", &entered);
    let run_id = handle.id().clone();
    let stream = expect_ok(RuntimeHandle::run_event_stream(&run_id), "run stream");

    let first = expect_ok(
        runtime.steer_run(RunSteerRequest::new(
            run_id.clone(),
            HostValue::String("focus on tests".to_owned()),
        )),
        "first steer",
    );
    let second = expect_ok(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Integer(7))),
        "second steer",
    );
    assert!(second.sequence() > first.sequence());

    gate.open();
    let _outcome = expect_ok(block_on(handle.wait()), "completed run");

    let entries = read_all(&runtime, &instance, &stream);
    assert_eq!(
        status_states(&entries),
        vec![RunState::Running, RunState::Completed]
    );
    assert_eq!(
        user_inputs(&entries),
        vec![
            HostValue::String("focus on tests".to_owned()),
            HostValue::Integer(7)
        ]
    );
    for (expected, entry) in (1u64..).zip(entries.iter()) {
        assert_eq!(entry.sequence().get(), expected);
    }
    assert_eq!(entries.len(), 4);

    let rejected = expect_err(runtime.steer_run(RunSteerRequest::new(
        run_id.clone(),
        HostValue::String("after completion".to_owned()),
    )));
    assert_eq!(rejected.code(), RuntimeErrorCode::RunInputRejected);
    let after = read_all(&runtime, &instance, &stream);
    assert_eq!(after.len(), entries.len());
    assert_eq!(user_inputs(&after), user_inputs(&entries));

    let cancel_runtime = gated_runtime();
    let cancel_instance = start_app_with(
        &cancel_runtime.0,
        "lua.persist.cancel",
        RUN_APP_SOURCE,
        Vec::new(),
    );
    let cancel_handle = start_gated_run(
        &cancel_runtime.0,
        &cancel_instance,
        "run",
        &cancel_runtime.2,
    );
    let cancel_id = cancel_handle.id().clone();
    assert!(cancel_runtime.0.cancel_run(&cancel_id));
    cancel_runtime.1.open();
    let cancelled = expect_err(block_on(cancel_handle.wait()));
    assert_eq!(cancelled.code(), RuntimeErrorCode::RunCancelled);
    let cancel_stream = expect_ok(
        RuntimeHandle::run_event_stream(&cancel_id),
        "cancel run stream",
    );
    let cancel_entries = read_all(&cancel_runtime.0, &cancel_instance, &cancel_stream);
    assert_eq!(
        status_states(&cancel_entries),
        vec![RunState::Running, RunState::Cancelling, RunState::Cancelled]
    );
    expect_ok(
        block_on(cancel_runtime.0.stop_app(&cancel_instance)),
        "stop cancelled instance",
    );

    let failure_runtime = Runtime::without_provider();
    let failure_instance = start_app_with(
        &failure_runtime,
        "lua.persist.fail",
        RUN_APP_SOURCE,
        Vec::new(),
    );
    let failure_handle = expect_ok(
        failure_runtime.start_run(&failure_instance, "fail", HostValue::Null),
        "failing run",
    );
    let failure_id = failure_handle.id().clone();
    let failure_error = expect_err(block_on(failure_handle.wait()));
    assert_eq!(failure_error.code(), RuntimeErrorCode::LuaFailed);
    let failure_stream = expect_ok(
        RuntimeHandle::run_event_stream(&failure_id),
        "failure run stream",
    );
    let failure_entries = read_all(&failure_runtime, &failure_instance, &failure_stream);
    assert_eq!(
        status_states(&failure_entries),
        vec![RunState::Running, RunState::Failed]
    );
    expect_ok(
        block_on(failure_runtime.stop_app(&failure_instance)),
        "stop failure instance",
    );
    expect_ok(
        block_on(runtime.stop_app(&instance)),
        "stop steered instance",
    );
}

#[test]
fn append_failure_rolls_back_steer_input_without_consuming_sequence() {
    let limits = expect_ok(
        EventLogLimits::new(ValueLimits::default(), 2, 4, 8, 16),
        "small log limits",
    );
    let (runtime, gate, entered) = gated_runtime_with_log(limits);
    let instance = start_app_with(&runtime, "lua.persist.quota", RUN_APP_SOURCE, Vec::new());
    let handle = start_gated_run(&runtime, &instance, "run", &entered);
    let run_id = handle.id().clone();

    let accepted = expect_ok(
        runtime.steer_run(RunSteerRequest::new(
            run_id.clone(),
            HostValue::String("kept".to_owned()),
        )),
        "first steer fits quota",
    );
    let rejected = expect_err(runtime.steer_run(RunSteerRequest::new(
        run_id.clone(),
        HostValue::String("rolled back".to_owned()),
    )));
    assert_eq!(rejected.code(), RuntimeErrorCode::EventLogFull);

    let first = match expect_ok(
        runtime.take_run_input(&instance, &run_id),
        "take accepted input",
    ) {
        Some(input) => input,
        None => panic!("the accepted input must remain queued"),
    };
    assert_eq!(first.sequence(), accepted.sequence());
    assert_eq!(first.input(), &HostValue::String("kept".to_owned()));
    assert!(expect_ok(
        runtime.take_run_input(&instance, &run_id),
        "rolled back input must not be queued",
    )
    .is_none());

    gate.open();
    let _outcome = expect_ok(block_on(handle.wait()), "run completion");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop quota instance");
}

#[test]
fn tool_facts_are_persisted_with_matching_call_ids_and_rejections_are_not_logged() {
    let runtime = Runtime::without_provider();
    let tool = LuaPackage::new("lua.persist.tool", "1.0.0")
        .provide("lua.persist.tool.service")
        .with_source(PackageSource::inline(
            TOOL_SOURCE,
            "@lua.persist.tool/init.lua",
        ));
    let app = LuaPackage::new("lua.persist.app", "1.0.0")
        .require("lua.persist.tool.service")
        .with_source(PackageSource::inline(
            APP_SOURCE,
            "@lua.persist.app/init.lua",
        ));
    let instance = expect_ok(
        block_on(runtime.start_app(app, vec![tool])),
        "start tool app",
    );
    let tool_stream = expect_ok(RuntimeHandle::tool_event_stream(), "tool stream");

    let arguments = HostValue::map([("text".to_owned(), HostValue::String("hello".to_owned()))]);
    let denied = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        arguments.clone(),
    )));
    assert_eq!(denied.code(), RuntimeErrorCode::CapabilityUndeclared);
    assert!(read_all(&runtime, &instance, &tool_stream).is_empty());

    grant_tool_call(&runtime, &instance, "lua.persist.app");
    let value = expect_ok(
        block_on(runtime.invoke_tool(&instance, "echo", arguments.clone())),
        "echo invocation",
    );
    assert_eq!(
        value.get("echoed"),
        Some(&HostValue::String("hello".to_owned()))
    );

    let entries = read_all(&runtime, &instance, &tool_stream);
    assert_eq!(entries.len(), 2);
    let (call_id, tool_name) = match entries[0].kind() {
        EventLogKind::ToolCall(call) => (call.call_id().to_owned(), call.tool().to_owned()),
        other => panic!("expected tool_call first, got {other:?}"),
    };
    assert_eq!(tool_name, "echo");
    match entries[1].kind() {
        EventLogKind::ToolResult(result) => {
            assert_eq!(result.call_id(), call_id);
            assert_eq!(result.payload().get("ok"), Some(&HostValue::Bool(true)));
        }
        other => panic!("expected tool_result second, got {other:?}"),
    }

    let invalid = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        HostValue::map([("wrong".to_owned(), HostValue::String("value".to_owned()))]),
    )));
    assert_eq!(invalid.code(), RuntimeErrorCode::InvalidArgument);
    let unknown = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "missing",
        HostValue::map([("text".to_owned(), HostValue::String("x".to_owned()))]),
    )));
    assert_eq!(unknown.code(), RuntimeErrorCode::ToolFailed);
    assert_eq!(read_all(&runtime, &instance, &tool_stream).len(), 2);

    let failed = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "failer",
        HostValue::map([("x".to_owned(), HostValue::Integer(1))]),
    )));
    assert_eq!(failed.code(), RuntimeErrorCode::ToolFailed);
    let after_failure = read_all(&runtime, &instance, &tool_stream);
    assert_eq!(after_failure.len(), 4);
    let (failed_id, failed_tool) = match after_failure[2].kind() {
        EventLogKind::ToolCall(call) => (call.call_id().to_owned(), call.tool().to_owned()),
        other => panic!("expected failure tool_call, got {other:?}"),
    };
    assert_eq!(failed_tool, "failer");
    match after_failure[3].kind() {
        EventLogKind::ToolResult(result) => {
            assert_eq!(result.call_id(), failed_id);
            assert_eq!(result.payload().get("ok"), Some(&HostValue::Bool(false)));
        }
        other => panic!("expected failure tool_result, got {other:?}"),
    }
    expect_ok(block_on(runtime.stop_app(&instance)), "stop tool app");
}

#[test]
fn lua_tool_invocations_are_logged_in_the_owning_run_stream() {
    let (runtime, gate, entered) = gated_runtime();
    let tool = LuaPackage::new("lua.persist.tool", "1.0.0")
        .provide("lua.persist.tool.service")
        .with_source(PackageSource::inline(
            TOOL_SOURCE,
            "@lua.persist.tool/init.lua",
        ));
    let app = LuaPackage::new("lua.persist.app", "1.0.0")
        .require("lua.persist.tool.service")
        .with_source(PackageSource::inline(
            APP_SOURCE,
            "@lua.persist.app/init.lua",
        ));
    let instance = expect_ok(block_on(runtime.start_app(app, vec![tool])), "start app");
    grant_tool_call(&runtime, &instance, "lua.persist.app");
    let handle = start_gated_run(&runtime, &instance, "run_tool", &entered);
    let run_id = handle.id().clone();
    gate.open();
    let outcome = expect_ok(block_on(handle.wait()), "tool run completion");
    assert_eq!(
        outcome
            .value()
            .get("value")
            .and_then(|value| value.get("echoed")),
        Some(&HostValue::String("answer".to_owned()))
    );
    let stream = expect_ok(RuntimeHandle::run_event_stream(&run_id), "run stream");
    let entries = read_all(&runtime, &instance, &stream);
    let kinds: Vec<&str> = entries.iter().map(|entry| entry.kind().as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "run_status_change",
            "tool_call",
            "tool_result",
            "run_status_change"
        ]
    );
    match (entries[1].kind(), entries[2].kind()) {
        (EventLogKind::ToolCall(call), EventLogKind::ToolResult(result)) => {
            assert_eq!(call.call_id(), result.call_id());
            assert_eq!(call.tool(), "echo");
        }
        other => panic!("expected matched tool call/result, got {other:?}"),
    }
    assert_eq!(
        status_states(&entries),
        vec![RunState::Running, RunState::Completed]
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn durable_run_status_facts_survive_file_reopen() {
    let temp = TempRoot::new("hooks");
    let runtime = Runtime::without_provider_with_event_log(Arc::new(expect_ok(
        EventLogService::open_file(temp.path(), EventLogLimits::default()),
        "open file log",
    )));
    let instance = start_app_with(&runtime, "lua.persist.file", RUN_APP_SOURCE, Vec::new());
    let outcome = expect_ok(
        block_on(runtime.run(&instance, "ready", HostValue::Null)),
        "ready run",
    );
    let run_id: RunId = outcome.run().clone();
    let stream = expect_ok(RuntimeHandle::run_event_stream(&run_id), "run stream");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
    drop(runtime);

    let reopened = Arc::new(common::expect_ok(EventLogService::open_file(
        temp.path(),
        EventLogLimits::default(),
    )));
    let runtime = Runtime::without_provider_with_event_log(Arc::clone(&reopened));
    let entries = read_all(&runtime, &instance, &stream);
    assert_eq!(
        status_states(&entries),
        vec![RunState::Running, RunState::Completed]
    );
}

#[test]
fn default_runtime_survives_more_than_256_runs_and_jobs_without_stream_quota_exhaustion() {
    let runtime = Runtime::without_provider();
    let instance = start_app_with(
        &runtime,
        "lua.persist.long-lived",
        r#"
freya.app.command("ready", function()
    return { ready = true }
end)
"#,
        Vec::new(),
    );
    let mut first_run = None;
    let mut middle_run = None;
    let mut last_run = None;
    for index in 0..260 {
        let outcome = expect_ok(
            block_on(runtime.run(&instance, "ready", HostValue::Null)),
            "sequential run on default runtime",
        );
        let run_id = outcome.run().clone();
        match index {
            0 => first_run = Some(run_id),
            256 => middle_run = Some(run_id),
            259 => last_run = Some(run_id),
            _ => {}
        }
    }
    for run_id in [first_run, middle_run, last_run] {
        let run_id = match run_id {
            Some(run_id) => run_id,
            None => panic!("a probe run id was not captured"),
        };
        let stream = expect_ok(RuntimeHandle::run_event_stream(&run_id), "run stream");
        let entries = read_all(&runtime, &instance, &stream);
        assert_eq!(
            status_states(&entries),
            vec![RunState::Running, RunState::Completed],
            "run {run_id} durable status ordering must stay readable after many streams"
        );
    }

    let mut first_job = None;
    let mut middle_job = None;
    let mut last_job = None;
    for index in 0..260 {
        let spec = expect_ok(JobSpec::new("long-lived", HostValue::Null), "job spec");
        let handle = expect_ok(
            runtime.submit_job(
                &instance,
                "lua.persist.long-lived",
                spec,
                |_context, _input| {
                    Box::pin(async { Ok(HostValue::Bool(true)) }) as freya_runtime::JobWorkFuture
                },
            ),
            "sequential job submission on default runtime",
        );
        let job_id = handle.job_id();
        let record = expect_ok(
            block_on(runtime.wait_job(&job_id)),
            "sequential job completion on default runtime",
        );
        assert_eq!(record.state(), freya_runtime::JobState::Succeeded);
        match index {
            0 => first_job = Some(job_id),
            256 => middle_job = Some(job_id),
            259 => last_job = Some(job_id),
            _ => {}
        }
    }
    for job_id in [first_job, middle_job, last_job] {
        let job_id = match job_id {
            Some(job_id) => job_id,
            None => panic!("a probe job id was not captured"),
        };
        let stream = expect_ok(
            freya_runtime::EventStreamId::new(job_id.to_string()),
            "job stream",
        );
        let entries = read_all(&runtime, &instance, &stream);
        let transitions: Vec<(String, String)> = entries
            .iter()
            .filter_map(|entry| match entry.kind() {
                EventLogKind::WorkflowTransition(transition) => {
                    Some((transition.from().to_owned(), transition.to().to_owned()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            transitions,
            vec![
                ("none".to_owned(), "queued".to_owned()),
                ("queued".to_owned(), "running".to_owned()),
                ("running".to_owned(), "succeeded".to_owned()),
            ],
            "job {job_id} durable transition ordering must stay readable after many streams"
        );
    }
    let streams = runtime.list_event_streams(&instance);
    assert!(
        streams.len() > 256,
        "the default runtime must retain more than 256 per-run/per-job streams: {}",
        streams.len()
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop long-lived app");
}
