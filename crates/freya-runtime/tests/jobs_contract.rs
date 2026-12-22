//! Contract tests for the generic `job/v1` background job primitive.
//!
//! These tests drive the public runtime handle and real Lua packages. They
//! assert the rules the primitive exists to preserve: jobs are bound to a live
//! app instance, plugin activation generation and kernel scope; submission is
//! non-blocking and bounded; work runs off the submitting realm thread and
//! failure or panic isolates to one job; cancellation is prompt and idempotent;
//! foreign, cross-instance, stale and forged identities fail closed; lifecycle
//! edges cancel work, wake waiters and remove records; and semantic job facts
//! are recorded in order on the documented durable stream.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use freya_capabilities::ScriptedGenerator;
use freya_runtime::{
    AppInstanceId, EventLogKind, EventLogLimits, EventLogService, EventStreamId, HostValue,
    JobFailure, JobId, JobProtocolVersion, JobSpec, JobState, LuaPackage, PackageSource, Runtime,
    RuntimeError, RuntimeErrorCode, RuntimeHandle, ValueLimits,
};
use purr_kit::inference::Provider;

use common::block_on;

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

const APP_ID: &str = "lua.jobs.app";
const PLUGIN_ID: &str = "lua.jobs.plugin";

const APP_SOURCE: &str = r#"
freya.context.register_service("lua.jobs.app.state", function()
    return state
end)
state = { last_job = nil, wait_result = nil }

freya.app.command("ready", function()
    return { ready = true }
end)

freya.app.command("ping", function()
    return { pong = true }
end)

freya.app.command("submit_echo", function(input)
    local receipt = freya.jobs.submit({
        label = input.label or "echo",
        input = input.input or {},
        run = function(work)
            if work.fail then
                error(work.message or "job exploded")
            end
            return { echoed = work.value, doubled = (work.value or 0) * 2 }
        end
    })
    return receipt
end)

freya.app.command("submit_and_wait", function(input)
    local receipt = freya.jobs.submit({
        label = "wait-task",
        input = input,
        run = function(work)
            return { value = work.value }
        end
    })
    state.last_job = receipt.job_id
    state.wait_result = nil
    freya.async.spawn(function()
        local ok, record = pcall(function()
            return freya.jobs.wait(receipt.job_id)
        end)
        if ok then
            state.wait_result = {
                ok = true,
                state = record.state,
                value = record.value,
                error = record.error
            }
        else
            state.wait_result = { ok = false, error = tostring(record) }
        end
    end)
    return { job_id = receipt.job_id }
end)

freya.app.command("status_owned", function(input)
    local ok, result = pcall(function()
        return freya.jobs.status(input.job_id)
    end)
    if ok then
        return { ok = true, state = result.state, label = result.label, value = result.value }
    end
    return { ok = false, error = tostring(result) }
end)

freya.app.command("cancel_owned", function(input)
    local ok, result = pcall(function()
        return freya.jobs.cancel(input.job_id)
    end)
    if ok then
        return { ok = true, cancelled = result }
    end
    return { ok = false, error = tostring(result) }
end)

freya.app.command("list_owned", function()
    local ok, result = pcall(function()
        return freya.jobs.list()
    end)
    if ok then
        return { ok = true, count = #result, first = result[1] and result[1].job_id or "" }
    end
    return { ok = false, error = tostring(result) }
end)

freya.app.command("submit_twice", function()
    local ok_first, first = pcall(function()
        return freya.jobs.submit({
            label = "first",
            run = function() return { ok = true } end
        })
    end)
    if not ok_first then
        return { error = tostring(first) }
    end
    local ok, second = pcall(function()
        return freya.jobs.submit({
            label = "second",
            run = function() return { ok = true } end
        })
    end)
    if ok then
        return { first = first.job_id, second = second.job_id }
    end
    return { first = first.job_id, error = tostring(second) }
end)
"#;

const PLUGIN_SOURCE: &str = r#"
freya.context.register_service("lua.jobs.plugin.service", function()
    return { ready = true }
end)

freya.context.register_service("lua.jobs.plugin.submit", function()
    return freya.jobs.submit({
        label = "plugin-job",
        run = function()
            return { from = "plugin" }
        end
    })
end)

freya.context.register_service("lua.jobs.plugin.status", function(job_id)
    local ok, result = pcall(function()
        return freya.jobs.status(job_id)
    end)
    if ok then
        return { ok = true, state = result.state }
    end
    return { ok = false, error = tostring(result) }
end)

freya.context.register_service("lua.jobs.plugin.list", function()
    return { count = #freya.jobs.list() }
end)
"#;

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{label}: {error}"),
    }
}

fn expect_err<T, E>(result: Result<T, E>, label: &str) -> E {
    match result {
        Ok(_) => panic!("{label}: expected an error"),
        Err(error) => error,
    }
}

fn expect_code<T>(result: Result<T, RuntimeError>, code: RuntimeErrorCode, label: &str) {
    let error = expect_err(result, label);
    assert_eq!(error.code(), code, "{label}: unexpected error code");
    assert!(!error.message().is_empty(), "{label}: empty message");
}

fn provider() -> Provider {
    let generator = common::expect_ok(ScriptedGenerator::with_text("scripted/model", "answer"));
    Provider::new(Arc::new(generator))
}

fn default_runtime() -> Runtime {
    Runtime::without_provider()
}

fn runtime_with_job_limits(capacity: usize, concurrency: usize) -> Runtime {
    expect_ok(
        Runtime::with_job_limits(provider(), capacity, concurrency),
        "Runtime::with_job_limits",
    )
}

fn app_package() -> LuaPackage {
    LuaPackage::new(APP_ID, "1.0.0")
        .provide("lua.jobs.app.state")
        .with_source(PackageSource::inline(
            APP_SOURCE,
            format!("@{APP_ID}/init.lua"),
        ))
}

fn plugin_package() -> LuaPackage {
    LuaPackage::new(PLUGIN_ID, "1.0.0")
        .provide("lua.jobs.plugin.service")
        .provide("lua.jobs.plugin.submit")
        .provide("lua.jobs.plugin.status")
        .provide("lua.jobs.plugin.list")
        .with_source(PackageSource::inline(
            PLUGIN_SOURCE,
            format!("@{PLUGIN_ID}/init.lua"),
        ))
}

fn start_app(runtime: &Runtime) -> AppInstanceId {
    expect_ok(
        block_on(runtime.start_app(app_package(), vec![plugin_package()])),
        "start_app",
    )
}

fn run_command(
    runtime: &Runtime,
    instance: &AppInstanceId,
    command: &str,
    input: HostValue,
) -> HostValue {
    let outcome = expect_ok(block_on(runtime.run(instance, command, input)), command);
    outcome.value().clone()
}

fn string_field(value: &HostValue, key: &str) -> String {
    match value.get(key) {
        Some(HostValue::String(text)) => text.clone(),
        other => panic!("expected string field `{key}`, got {other:?}"),
    }
}

fn job_id_field(value: &HostValue, key: &str) -> JobId {
    let text = string_field(value, key);
    let digits = text
        .strip_prefix("job:")
        .unwrap_or_else(|| panic!("job id `{text}` is not prefixed"));
    let sequence: u64 = digits
        .parse()
        .unwrap_or_else(|error| panic!("job id `{text}` is not numeric: {error}"));
    match JobId::new(sequence) {
        Some(id) => id,
        None => panic!("job id `{text}` must be non-zero"),
    }
}

fn pending_host_job(
    runtime: &Runtime,
    instance: &AppInstanceId,
    label: &str,
) -> freya_runtime::JobHandle {
    let spec = match JobSpec::new(label, HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("test spec: {error}"),
    };
    expect_ok(
        runtime.submit_job(instance, APP_ID, spec, move |_context, _input| {
            Box::pin(std::future::pending::<Result<HostValue, JobFailure>>())
        }),
        "submit pending job",
    )
}

fn gated_host_job(
    runtime: &Runtime,
    instance: &AppInstanceId,
    plugin: &str,
    label: &str,
) -> (
    freya_runtime::JobHandle,
    tokio::sync::oneshot::Sender<Result<HostValue, JobFailure>>,
) {
    let spec = match JobSpec::new(label, HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("test spec: {error}"),
    };
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let handle = expect_ok(
        runtime.submit_job(
            instance,
            plugin.to_owned(),
            spec,
            move |_context, _input| {
                Box::pin(async move {
                    match receiver.await {
                        Ok(result) => result,
                        Err(_) => match JobFailure::new("CANCELLED", "the gate was dropped") {
                            Ok(failure) => Err(failure),
                            Err(error) => panic!("test failure envelope: {error}"),
                        },
                    }
                })
            },
        ),
        "submit gated job",
    );
    (handle, sender)
}

fn wait_until_running(runtime: &Runtime, job_id: JobId, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match runtime.job(&job_id) {
            Ok(record) if record.state() == JobState::Running => return,
            Ok(_) => {}
            Err(error) => panic!("{label}: job lookup failed: {error}"),
        }
        if Instant::now() >= deadline {
            panic!("{label}: the job never entered Running");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_service_state(runtime: &Runtime, instance: &AppInstanceId) -> HostValue {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let state = expect_ok(
            block_on(runtime.call_service(instance, "lua.jobs.app.state", HostValue::Null)),
            "read app state service",
        );
        if state.get("wait_result").is_some() {
            return state;
        }
        if Instant::now() >= deadline {
            panic!("the Lua job wait task never resumed");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-jobs-{label}-{}-{counter}",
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

fn wait_outcome_in_thread(
    handle: RuntimeHandle,
    job_id: JobId,
) -> Receiver<Result<freya_runtime::JobRecord, RuntimeError>> {
    let (sender, receiver) = channel();
    let _spawned = thread::spawn(move || {
        let outcome = common::block_on(handle.wait_job(&job_id));
        let _sent = sender.send(outcome);
    });
    receiver
}

#[test]
fn lua_job_submit_runs_on_the_owning_realm_and_host_wait_returns_the_bounded_result() {
    let runtime = default_runtime();
    let instance = start_app(&runtime);
    let receipt = run_command(
        &runtime,
        &instance,
        "submit_echo",
        HostValue::map([
            ("label".to_owned(), HostValue::String("echo".to_owned())),
            (
                "input".to_owned(),
                HostValue::map([("value".to_owned(), HostValue::Integer(21))]),
            ),
        ]),
    );
    assert_eq!(
        receipt.get("protocol"),
        Some(&HostValue::String("job/v1".to_owned()))
    );
    assert_eq!(
        receipt.get("state"),
        Some(&HostValue::String("queued".to_owned()))
    );
    let job_id = job_id_field(&receipt, "job_id");
    let record = expect_ok(block_on(runtime.wait_job(&job_id)), "wait Lua job");
    assert_eq!(record.protocol(), JobProtocolVersion::V1);
    assert_eq!(record.state(), JobState::Succeeded);
    assert_eq!(record.job_id(), job_id);
    assert_eq!(record.instance_id(), &instance);
    assert_eq!(record.plugin_id().as_str(), APP_ID);
    assert_eq!(record.label(), "echo");
    assert_eq!(
        record.result(),
        Some(&HostValue::map([
            ("echoed".to_owned(), HostValue::Integer(21)),
            ("doubled".to_owned(), HostValue::Integer(42)),
        ]))
    );
    assert!(record.failure().is_none());

    let record_via_lua = run_command(
        &runtime,
        &instance,
        "status_owned",
        HostValue::map([("job_id".to_owned(), HostValue::String(job_id.to_string()))]),
    );
    assert_eq!(record_via_lua.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        record_via_lua.get("state"),
        Some(&HostValue::String("succeeded".to_owned()))
    );
    assert_eq!(
        record_via_lua.get("value"),
        Some(&HostValue::map([
            ("echoed".to_owned(), HostValue::Integer(21)),
            ("doubled".to_owned(), HostValue::Integer(42)),
        ]))
    );
    let listed = run_command(&runtime, &instance, "list_owned", HostValue::Null);
    assert_eq!(listed.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(listed.get("count"), Some(&HostValue::Integer(1)));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn lua_job_wait_suspends_a_tracked_task_and_resumes_with_the_terminal_record() {
    let runtime = default_runtime();
    let instance = start_app(&runtime);
    let receipt = run_command(
        &runtime,
        &instance,
        "submit_and_wait",
        HostValue::map([("value".to_owned(), HostValue::Integer(9))]),
    );
    let job_id = job_id_field(&receipt, "job_id");
    let state = wait_for_service_state(&runtime, &instance);
    let wait_result = match state.get("wait_result") {
        Some(value) => value,
        None => panic!("the wait result is missing"),
    };
    assert_eq!(wait_result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        wait_result.get("state"),
        Some(&HostValue::String("succeeded".to_owned()))
    );
    assert_eq!(
        wait_result.get("value"),
        Some(&HostValue::map([(
            "value".to_owned(),
            HostValue::Integer(9)
        )]))
    );
    // The job is still readable and the realm owner thread stayed schedulable
    // while the tracked task was suspended.
    let record = expect_ok(block_on(runtime.wait_job(&job_id)), "wait job after task");
    assert_eq!(record.state(), JobState::Succeeded);
    let pong = run_command(&runtime, &instance, "ping", HostValue::Null);
    assert_eq!(pong.get("pong"), Some(&HostValue::Bool(true)));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn lua_job_failure_and_host_panic_isolate_to_their_own_job() {
    let runtime = default_runtime();
    let instance = start_app(&runtime);
    let failed = run_command(
        &runtime,
        &instance,
        "submit_echo",
        HostValue::map([
            ("label".to_owned(), HostValue::String("fails".to_owned())),
            (
                "input".to_owned(),
                HostValue::map([
                    ("fail".to_owned(), HostValue::Bool(true)),
                    (
                        "message".to_owned(),
                        HostValue::String("job exploded".to_owned()),
                    ),
                ]),
            ),
        ]),
    );
    let failed_id = job_id_field(&failed, "job_id");
    let failed_record = expect_ok(block_on(runtime.wait_job(&failed_id)), "wait failed job");
    assert_eq!(failed_record.state(), JobState::Failed);
    let failure = match failed_record.failure() {
        Some(failure) => failure,
        None => panic!("a failed job must carry a structured failure"),
    };
    assert_eq!(failure.code(), "CALLBACK_FAILED");
    assert!(failure.message().contains("job exploded"), "{failure:?}");
    assert!(failed_record.result().is_none());

    // The realm and unrelated jobs remain healthy.
    let ok = run_command(
        &runtime,
        &instance,
        "submit_echo",
        HostValue::map([
            ("label".to_owned(), HostValue::String("ok".to_owned())),
            (
                "input".to_owned(),
                HostValue::map([("value".to_owned(), HostValue::Integer(4))]),
            ),
        ]),
    );
    let ok_record = expect_ok(
        block_on(runtime.wait_job(&job_id_field(&ok, "job_id"))),
        "wait healthy job",
    );
    assert_eq!(ok_record.state(), JobState::Succeeded);

    // A host work future that panics fails only that job; the host executor
    // and later jobs keep working.
    let spec = match JobSpec::new("panic-future", HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("test spec: {error}"),
    };
    let panic_future = expect_ok(
        runtime.submit_job(&instance, APP_ID, spec, move |_context, _input| {
            Box::pin(async move { panic!("host job future panicked") })
        }),
        "submit panicking future",
    );
    let panic_record = expect_ok(
        block_on(runtime.wait_job(&panic_future.job_id())),
        "wait panicking future job",
    );
    assert_eq!(panic_record.state(), JobState::Failed);
    assert_eq!(
        panic_record.failure().map(JobFailure::code),
        Some("JOB_PANICKED")
    );

    let spec = match JobSpec::new("panic-closure", HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("test spec: {error}"),
    };
    let panic_closure = expect_ok(
        runtime.submit_job(&instance, APP_ID, spec, move |_context, _input| {
            panic!("host job closure panicked");
        }),
        "submit panicking closure",
    );
    let closure_record = expect_ok(
        block_on(runtime.wait_job(&panic_closure.job_id())),
        "wait panicking closure job",
    );
    assert_eq!(closure_record.state(), JobState::Failed);
    assert_eq!(
        closure_record.failure().map(JobFailure::code),
        Some("JOB_PANICKED")
    );

    let (handle, sender) = gated_host_job(&runtime, &instance, APP_ID, "after-panic");
    let _sent = sender.send(Ok(HostValue::String("alive".to_owned())));
    let record = expect_ok(block_on(handle.wait()), "wait job after panics");
    assert_eq!(record.state(), JobState::Succeeded);
    assert_eq!(
        record.result(),
        Some(&HostValue::String("alive".to_owned()))
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn cancellation_is_prompt_for_queued_and_running_jobs_and_idempotent() {
    let runtime = runtime_with_job_limits(4, 1);
    let instance = start_app(&runtime);
    let running = pending_host_job(&runtime, &instance, "running");
    let queued = pending_host_job(&runtime, &instance, "queued");
    let later = pending_host_job(&runtime, &instance, "later");
    wait_until_running(&runtime, running.job_id(), "first job");
    assert_eq!(
        runtime.job(&queued.job_id()).map(|record| record.state()),
        Ok(JobState::Queued)
    );

    assert_eq!(runtime.cancel_job(&queued.job_id()), Ok(true));
    assert_eq!(runtime.cancel_job(&queued.job_id()), Ok(false));
    expect_code(
        block_on(runtime.wait_job(&queued.job_id())),
        RuntimeErrorCode::JobCancelled,
        "cancelled queued job",
    );
    assert_eq!(
        runtime.job(&queued.job_id()).map(|record| record.state()),
        Ok(JobState::Cancelled)
    );

    assert_eq!(runtime.cancel_job(&running.job_id()), Ok(true));
    assert_eq!(runtime.cancel_job(&running.job_id()), Ok(false));
    let error = expect_err(
        block_on(runtime.wait_job(&running.job_id())),
        "cancelled running job",
    );
    assert_eq!(error.code(), RuntimeErrorCode::JobCancelled);
    assert_eq!(
        runtime.job(&running.job_id()).map(|record| record.state()),
        Ok(JobState::Cancelled)
    );

    // Cancelling the running job frees its slot so the next queued job runs.
    wait_until_running(&runtime, later.job_id(), "later job");
    assert_eq!(runtime.cancel_job(&later.job_id()), Ok(true));
    expect_code(
        block_on(runtime.wait_job(&later.job_id())),
        RuntimeErrorCode::JobCancelled,
        "cancelled later job",
    );
    let forged = match JobId::new(999_999_999) {
        Some(id) => id,
        None => panic!("forged id must be non-zero"),
    };
    expect_code(
        runtime.cancel_job(&forged),
        RuntimeErrorCode::JobNotFound,
        "forged cancel",
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn foreign_cross_instance_stale_and_forged_job_identities_fail_closed() {
    let runtime = default_runtime();
    let first = start_app(&runtime);
    let second = start_app(&runtime);
    let receipt = run_command(
        &runtime,
        &first,
        "submit_echo",
        HostValue::map([(
            "input".to_owned(),
            HostValue::map([("value".to_owned(), HostValue::Integer(5))]),
        )]),
    );
    let job_id = job_id_field(&receipt, "job_id");
    let record = expect_ok(block_on(runtime.wait_job(&job_id)), "wait first job");
    assert_eq!(record.state(), JobState::Succeeded);

    let input = HostValue::map([("job_id".to_owned(), HostValue::String(job_id.to_string()))]);
    // The app package owns the job, so its own status command succeeds.
    let own_status = run_command(&runtime, &first, "status_owned", input.clone());
    assert_eq!(own_status.get("ok"), Some(&HostValue::Bool(true)));

    // The private plugin in the same instance and the app of another instance
    // are different plugin activation bindings and reject the job identity.
    let plugin_status = expect_ok(
        block_on(runtime.call_service(
            &first,
            "lua.jobs.plugin.status",
            HostValue::String(job_id.to_string()),
        )),
        "plugin status service",
    );
    assert_eq!(plugin_status.get("ok"), Some(&HostValue::Bool(false)));
    assert!(
        string_field(&plugin_status, "error").contains("JOB_REJECTED"),
        "{plugin_status:?}"
    );

    let cross_status = run_command(&runtime, &second, "status_owned", input.clone());
    assert_eq!(cross_status.get("ok"), Some(&HostValue::Bool(false)));
    assert!(
        string_field(&cross_status, "error").contains("JOB_REJECTED"),
        "{cross_status:?}"
    );
    let cross_cancel = run_command(&runtime, &second, "cancel_owned", input.clone());
    assert_eq!(cross_cancel.get("ok"), Some(&HostValue::Bool(false)));
    assert!(
        string_field(&cross_cancel, "error").contains("JOB_REJECTED"),
        "{cross_cancel:?}"
    );

    // Even the same numeric job identity is a different job on the second
    // instance: its own listing stays empty.
    let second_listing = run_command(&runtime, &second, "list_owned", HostValue::Null);
    assert_eq!(second_listing.get("count"), Some(&HostValue::Integer(0)));

    // Forged identities fail closed through both host and Lua paths.
    let forged = match JobId::new(999_999_999) {
        Some(id) => id,
        None => panic!("forged id must be non-zero"),
    };
    expect_code(
        runtime.job(&forged),
        RuntimeErrorCode::JobNotFound,
        "forged host record",
    );
    expect_code(
        runtime.cancel_job(&forged),
        RuntimeErrorCode::JobNotFound,
        "forged host cancel",
    );
    expect_code(
        block_on(runtime.wait_job(&forged)),
        RuntimeErrorCode::JobNotFound,
        "forged host wait",
    );
    let forged_input =
        HostValue::map([("job_id".to_owned(), HostValue::String(forged.to_string()))]);
    let forged_status = run_command(&runtime, &first, "status_owned", forged_input.clone());
    assert_eq!(forged_status.get("ok"), Some(&HostValue::Bool(false)));
    assert!(
        string_field(&forged_status, "error").contains("JOB_REJECTED"),
        "{forged_status:?}"
    );
    let malformed = HostValue::map([("job_id".to_owned(), HostValue::String("job:0".to_owned()))]);
    let malformed_status = run_command(&runtime, &first, "status_owned", malformed);
    assert_eq!(malformed_status.get("ok"), Some(&HostValue::Bool(false)));

    // Two instances and plugins are isolated in listings as well.
    let plugin_receipt = expect_ok(
        block_on(runtime.call_service(&first, "lua.jobs.plugin.submit", HostValue::Null)),
        "plugin submit service",
    );
    let plugin_job_id = job_id_field(&plugin_receipt, "job_id");
    let plugin_record = expect_ok(
        block_on(runtime.wait_job(&plugin_job_id)),
        "wait plugin job",
    );
    assert_eq!(plugin_record.plugin_id().as_str(), PLUGIN_ID);
    let app_listing = run_command(&runtime, &first, "list_owned", HostValue::Null);
    assert_eq!(app_listing.get("count"), Some(&HostValue::Integer(1)));
    let plugin_listing = expect_ok(
        block_on(runtime.call_service(&first, "lua.jobs.plugin.list", HostValue::Null)),
        "plugin list service",
    );
    assert_eq!(plugin_listing.get("count"), Some(&HostValue::Integer(1)));
    let instance_listing = expect_ok(runtime.list_jobs(&first), "host list jobs");
    assert_eq!(instance_listing.len(), 2);

    expect_ok(block_on(runtime.stop_app(&first)), "stop first");
    expect_ok(block_on(runtime.stop_app(&second)), "stop second");
}

#[test]
fn capacity_oversized_inputs_and_malformed_submissions_are_rejected() {
    let runtime = runtime_with_job_limits(1, 1);
    let instance = start_app(&runtime);
    let running = pending_host_job(&runtime, &instance, "fills-capacity");
    wait_until_running(&runtime, running.job_id(), "capacity job");

    let spec = match JobSpec::new("second", HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("test spec: {error}"),
    };
    expect_code(
        runtime.submit_job(&instance, APP_ID, spec, move |_context, _input| {
            Box::pin(async { Ok(HostValue::Null) })
        }),
        RuntimeErrorCode::JobFull,
        "over-capacity submission",
    );
    // A Lua submission observes the same bounded capacity as JOB_FULL.
    let receipt = run_command(&runtime, &instance, "submit_twice", HostValue::Null);
    assert!(
        string_field(&receipt, "error").contains("JOB_FULL"),
        "{receipt:?}"
    );

    // Oversized input and label rejection happen before acceptance.
    let oversized = HostValue::String("x".repeat(ValueLimits::default().max_string_bytes + 1));
    let spec = match JobSpec::new("oversized", oversized) {
        Ok(spec) => spec,
        Err(error) => panic!("the test label is valid: {error}"),
    };
    expect_code(
        runtime.submit_job(&instance, APP_ID, spec, move |_context, _input| {
            Box::pin(async { Ok(HostValue::Null) })
        }),
        RuntimeErrorCode::JobRejected,
        "oversized job input",
    );
    assert!(JobSpec::new("", HostValue::Null).is_err());
    let spec = match JobSpec::new("missing-plugin", HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("test spec: {error}"),
    };
    expect_code(
        runtime.submit_job(
            &instance,
            "lua.jobs.absent",
            spec,
            move |_context, _input| Box::pin(async { Ok(HostValue::Null) }),
        ),
        RuntimeErrorCode::JobRejected,
        "inactive plugin submission",
    );
    let unknown_instance = missing_instance_id(&runtime);
    let unknown_spec = match JobSpec::new("stopped-instance", HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("test spec: {error}"),
    };
    expect_code(
        runtime.submit_job(
            &unknown_instance,
            APP_ID,
            unknown_spec,
            move |_context, _input| Box::pin(async { Ok(HostValue::Null) }),
        ),
        RuntimeErrorCode::InstanceNotFound,
        "stopped instance submission",
    );
    assert_eq!(runtime.cancel_job(&running.job_id()), Ok(true));
    expect_code(
        block_on(runtime.wait_job(&running.job_id())),
        RuntimeErrorCode::JobCancelled,
        "cancel capacity job",
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

fn missing_instance_id(runtime: &Runtime) -> AppInstanceId {
    let instance = start_app(runtime);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop probe instance");
    instance
}

#[test]
fn dropping_handles_and_wait_futures_does_not_cancel_or_leak_the_job() {
    let runtime = default_runtime();
    let instance = start_app(&runtime);
    let (handle, sender) = gated_host_job(&runtime, &instance, APP_ID, "detached");
    let job_id = handle.job_id();
    let wait = runtime.wait_job(&job_id);
    drop(wait);
    drop(handle);
    // Dropping the observer handle and wait future left the job running.
    let _sent = sender.send(Ok(HostValue::String("finished".to_owned())));
    let record = expect_ok(block_on(runtime.wait_job(&job_id)), "wait detached job");
    assert_eq!(record.state(), JobState::Succeeded);
    assert_eq!(
        record.result(),
        Some(&HostValue::String("finished".to_owned()))
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn stopping_an_instance_cancels_running_and_queued_jobs_wakes_waiters_and_removes_records() {
    let runtime = runtime_with_job_limits(4, 1);
    let instance = start_app(&runtime);
    let running = pending_host_job(&runtime, &instance, "running");
    let queued = pending_host_job(&runtime, &instance, "queued");
    wait_until_running(&runtime, running.job_id(), "running job");
    let running_id = running.job_id();
    let queued_id = queued.job_id();
    let running_waiter = wait_outcome_in_thread(runtime.handle(), running_id);
    let queued_waiter = wait_outcome_in_thread(runtime.handle(), queued_id);
    // Give both waiter tasks a moment to subscribe before stopping.
    thread::sleep(Duration::from_millis(20));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");

    for (waiter, label) in [
        (running_waiter, "running job waiter"),
        (queued_waiter, "queued job waiter"),
    ] {
        let outcome = match waiter.recv_timeout(Duration::from_secs(3)) {
            Ok(outcome) => outcome,
            Err(RecvTimeoutError::Timeout) => panic!("{label}: waiter did not wake"),
            Err(error) => panic!("{label}: waiter channel failed: {error}"),
        };
        let error = expect_err(outcome, label);
        assert_eq!(error.code(), RuntimeErrorCode::JobCancelled, "{label}");
    }
    expect_code(
        runtime.job(&running_id),
        RuntimeErrorCode::JobNotFound,
        "stopped record",
    );
    expect_code(
        runtime.cancel_job(&running_id),
        RuntimeErrorCode::JobNotFound,
        "stopped cancel",
    );
    assert!(runtime.list_jobs(&instance).is_err());
}

#[test]
fn dropping_the_runtime_cancels_pending_jobs_without_hanging() {
    let runtime = runtime_with_job_limits(4, 1);
    let instance = start_app(&runtime);
    let running = pending_host_job(&runtime, &instance, "runtime-drop");
    wait_until_running(&runtime, running.job_id(), "runtime drop job");
    drop(running);
    drop(runtime);
}

#[test]
fn durable_job_facts_are_ordered_and_readable_after_stop_and_file_reopen() {
    let temp = TempRoot::new("durable");
    let runtime = Runtime::without_provider_with_event_log(Arc::new(expect_ok(
        EventLogService::open_file(temp.path(), EventLogLimits::default()),
        "open file log",
    )));
    let instance = start_app(&runtime);
    let receipt = run_command(
        &runtime,
        &instance,
        "submit_echo",
        HostValue::map([
            ("label".to_owned(), HostValue::String("durable".to_owned())),
            (
                "input".to_owned(),
                HostValue::map([("value".to_owned(), HostValue::Integer(7))]),
            ),
        ]),
    );
    let job_id = job_id_field(&receipt, "job_id");
    let record = expect_ok(block_on(runtime.wait_job(&job_id)), "wait durable job");
    assert_eq!(record.state(), JobState::Succeeded);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");

    let stream = expect_ok(EventStreamId::new(job_id.to_string()), "job stream id");
    let entries = expect_ok(
        runtime.read_events(&instance, &stream, None, 16),
        "read job facts",
    );
    let transitions: Vec<(String, String, HostValue)> = entries
        .iter()
        .map(|entry| match entry.kind() {
            EventLogKind::WorkflowTransition(transition) => (
                transition.from().to_owned(),
                transition.to().to_owned(),
                transition.payload().clone(),
            ),
            other => panic!("expected workflow_transition job fact, got {other:?}"),
        })
        .collect();
    assert_eq!(
        transitions
            .iter()
            .map(|(from, to, _)| (from.as_str(), to.as_str()))
            .collect::<Vec<_>>(),
        [
            ("none", "queued"),
            ("queued", "running"),
            ("running", "succeeded")
        ]
    );
    assert_eq!(
        transitions[0].2.get("protocol"),
        Some(&HostValue::String("job/v1".to_owned()))
    );
    assert_eq!(
        transitions[0].2.get("input"),
        Some(&HostValue::map([(
            "value".to_owned(),
            HostValue::Integer(7)
        )]))
    );
    assert_eq!(
        transitions[2].2.get("result"),
        Some(&HostValue::map([
            ("echoed".to_owned(), HostValue::Integer(7)),
            ("doubled".to_owned(), HostValue::Integer(14)),
        ]))
    );
    drop(runtime);

    // The file-backed durable log recovers the same ordered job facts when a
    // fresh runtime opens it; persisted records are readable data and grant no
    // authority to a new runtime.
    let reopened = Runtime::without_provider_with_event_log(Arc::new(expect_ok(
        EventLogService::open_file(temp.path(), EventLogLimits::default()),
        "reopen file log",
    )));
    let recovered = expect_ok(
        reopened.read_events(&instance, &stream, None, 16),
        "read recovered job facts",
    );
    assert_eq!(recovered.len(), 3);
    expect_code(
        reopened.job(&job_id),
        RuntimeErrorCode::JobNotFound,
        "persisted job record grants no authority",
    );
}

#[test]
fn durable_submission_is_fail_closed_when_the_event_log_rejects_the_queued_fact() {
    let tiny = match EventLogLimits::new(ValueLimits::new(2, 2, 8), 8, 4, 8, 16) {
        Ok(limits) => limits,
        Err(error) => panic!("test event log limits: {error}"),
    };
    let runtime = Runtime::without_provider_with_event_log(Arc::new(expect_ok(
        EventLogService::in_memory_with_limits(tiny),
        "in-memory log with tiny limits",
    )));
    let instance = start_app(&runtime);
    let spec = match JobSpec::new("rejected-durable", HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("test spec: {error}"),
    };
    expect_code(
        runtime.submit_job(&instance, APP_ID, spec, move |_context, _input| {
            Box::pin(async { Ok(HostValue::Null) })
        }),
        RuntimeErrorCode::EventLogInvalid,
        "fail-closed durable job submission",
    );
    assert!(expect_ok(runtime.list_jobs(&instance), "list jobs").is_empty());
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn active_job_work_never_blocks_the_owning_realm_and_cross_realm_waits_do_not_deadlock() {
    let runtime = runtime_with_job_limits(8, 2);
    let instance = start_app(&runtime);
    let running = pending_host_job(&runtime, &instance, "pending");
    wait_until_running(&runtime, running.job_id(), "pending host job");
    // The realm owner thread keeps serving commands while host work pends.
    let ping = run_command(&runtime, &instance, "ping", HostValue::Null);
    assert_eq!(ping.get("pong"), Some(&HostValue::Bool(true)));
    let receipt = run_command(
        &runtime,
        &instance,
        "submit_echo",
        HostValue::map([(
            "input".to_owned(),
            HostValue::map([("value".to_owned(), HostValue::Integer(3))]),
        )]),
    );
    let lua_job = job_id_field(&receipt, "job_id");
    let record = expect_ok(block_on(runtime.wait_job(&lua_job)), "wait Lua job");
    assert_eq!(record.state(), JobState::Succeeded);
    assert_eq!(runtime.cancel_job(&running.job_id()), Ok(true));
    expect_code(
        block_on(runtime.wait_job(&running.job_id())),
        RuntimeErrorCode::JobCancelled,
        "cancel pending host job",
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}
