//! The immutable `freya.jobs` Lua SDK over the host job seam.
//!
//! These tests drive a controlled [`HostDispatcher`] that records submit,
//! status, cancel, list and wait calls and settles continuations from the test
//! thread. They assert the rules the SDK exists to preserve: the module is an
//! immutable closed surface, the submit spec is closed and bounded, the work
//! callback stays in the owning realm as a Rust-issued callback identity,
//! awaitable `wait` suspends through the tracked task bridge without blocking
//! the realm owner thread, identity always comes from the Rust-owned call
//! context and an absent host capability reports `HOST_UNAVAILABLE`.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, HostContinuation, HostDispatcher, HostJobRequest, HostLlmRequest, HostLlmResponse,
    HostValue, LuaHost, LuaHostError, LuaHostErrorCode,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

struct RecordedSubmit {
    request: HostJobRequest,
    context: CallContext,
}

struct RecordedWait {
    job_id: u64,
    continuation: HostContinuation,
    context: CallContext,
}

struct JobsDispatcher {
    submits: Mutex<Vec<RecordedSubmit>>,
    status_calls: Mutex<Vec<(u64, CallContext)>>,
    cancel_calls: Mutex<Vec<(u64, CallContext)>>,
    list_calls: Mutex<Vec<CallContext>>,
    waits: Mutex<VecDeque<RecordedWait>>,
}

impl JobsDispatcher {
    fn new() -> Self {
        Self {
            submits: Mutex::new(Vec::new()),
            status_calls: Mutex::new(Vec::new()),
            cancel_calls: Mutex::new(Vec::new()),
            list_calls: Mutex::new(Vec::new()),
            waits: Mutex::new(VecDeque::new()),
        }
    }

    fn take_submit(&self) -> RecordedSubmit {
        let mut submits = lock(&self.submits);
        if submits.is_empty() {
            panic!("no job submission was recorded");
        }
        submits.remove(0)
    }

    fn take_wait(&self) -> RecordedWait {
        let mut waits = lock(&self.waits);
        match waits.pop_front() {
            Some(wait) => wait,
            None => panic!("no job wait was recorded"),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn receipt_value(job_id: &str, state: &str, label: &str) -> HostValue {
    HostValue::map([
        (
            "protocol".to_owned(),
            HostValue::String("job/v1".to_owned()),
        ),
        ("job_id".to_owned(), HostValue::String(job_id.to_owned())),
        ("instance".to_owned(), HostValue::String("inst".to_owned())),
        ("plugin".to_owned(), HostValue::String("plugin".to_owned())),
        (
            "generation".to_owned(),
            HostValue::String("generation:1".to_owned()),
        ),
        ("label".to_owned(), HostValue::String(label.to_owned())),
        ("state".to_owned(), HostValue::String(state.to_owned())),
    ])
}

impl HostDispatcher for JobsDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the jobs dispatcher has no model provider",
        ))
    }

    fn invoke_tool(
        &self,
        _name: &str,
        _arguments: &HostValue,
        _context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the jobs dispatcher has no tools",
        ))
    }

    fn submit_job(
        &self,
        request: HostJobRequest,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        let label = request.label.clone();
        lock(&self.submits).push(RecordedSubmit {
            request,
            context: context.clone(),
        });
        Ok(receipt_value("job:7", "queued", &label))
    }

    fn job_status(&self, job_id: u64, context: &CallContext) -> Result<HostValue, LuaHostError> {
        lock(&self.status_calls).push((job_id, context.clone()));
        let mut record = match receipt_value("job:7", "failed", "answer") {
            HostValue::Map(map) => map,
            other => panic!("the test receipt must be a map, got {other:?}"),
        };
        let _previous = record.insert(
            "error".to_owned(),
            HostValue::map([
                (
                    "code".to_owned(),
                    HostValue::String("CALLBACK_FAILED".to_owned()),
                ),
                ("message".to_owned(), HostValue::String("boom".to_owned())),
            ]),
        );
        Ok(HostValue::Map(record))
    }

    fn cancel_job(&self, job_id: u64, context: &CallContext) -> Result<bool, LuaHostError> {
        lock(&self.cancel_calls).push((job_id, context.clone()));
        Ok(job_id == 7)
    }

    fn list_jobs(&self, context: &CallContext) -> Result<HostValue, LuaHostError> {
        lock(&self.list_calls).push(context.clone());
        Ok(HostValue::Array(vec![receipt_value(
            "job:7", "running", "answer",
        )]))
    }

    fn wait_job(
        &self,
        job_id: u64,
        continuation: HostContinuation,
        context: &CallContext,
    ) -> Result<(), LuaHostError> {
        lock(&self.waits).push_back(RecordedWait {
            job_id,
            continuation,
            context: context.clone(),
        });
        Ok(())
    }
}

fn controlled_host() -> (LuaHost, Arc<JobsDispatcher>) {
    let dispatcher = Arc::new(JobsDispatcher::new());
    (LuaHost::new(dispatcher.clone()), dispatcher)
}

fn jobs_context() -> CallContext {
    CallContext::new()
        .with_app("jobs.app")
        .with_instance("freya.instance.jobs")
        .with_plugin("jobs.app")
}

#[test]
fn submit_registers_the_callback_stays_in_the_owner_realm_and_returns_a_bounded_receipt() {
    let (host, dispatcher) = controlled_host();
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        return freya.jobs.submit({
            label = "summarize",
            input = { prompt = "hello", limit = 3 },
            run = function(input)
                return { echoed = input.prompt, limit = input.limit }
            end
        })
        "#,
        "@test/jobs-submit",
        jobs_context(),
    )));
    assert_eq!(
        value.get("job_id"),
        Some(&HostValue::String("job:7".to_owned()))
    );
    assert_eq!(
        value.get("state"),
        Some(&HostValue::String("queued".to_owned()))
    );
    assert_eq!(
        value.get("label"),
        Some(&HostValue::String("summarize".to_owned()))
    );
    assert_eq!(
        value.get("protocol"),
        Some(&HostValue::String("job/v1".to_owned()))
    );

    let recorded = dispatcher.take_submit();
    assert_eq!(recorded.request.label, "summarize");
    assert_eq!(
        recorded.request.input,
        HostValue::map([
            ("prompt".to_owned(), HostValue::String("hello".to_owned())),
            ("limit".to_owned(), HostValue::Integer(3)),
        ])
    );
    assert!(recorded.request.callback > 0);
    assert_eq!(recorded.context.app_id(), Some("jobs.app"));
    assert_eq!(recorded.context.instance_id(), Some("freya.instance.jobs"));
    assert_eq!(recorded.context.plugin_id(), Some("jobs.app"));

    // The callback identity names a function stored in this realm; invoking it
    // through the realm callback path runs the submitted work function with
    // only the bounded input value.
    let output = expect_ok(block_on(realm.call_callback(
        recorded.request.callback,
        HostValue::map([
            ("prompt".to_owned(), HostValue::String("world".to_owned())),
            ("limit".to_owned(), HostValue::Integer(9)),
        ]),
        CallContext::new(),
    )));
    assert_eq!(
        output,
        HostValue::map([
            ("echoed".to_owned(), HostValue::String("world".to_owned())),
            ("limit".to_owned(), HostValue::Integer(9)),
        ])
    );
    realm.shutdown();
}

#[test]
fn status_cancel_and_list_forward_owned_job_ids_and_the_caller_context() {
    let (host, dispatcher) = controlled_host();
    let realm = expect_ok(host.start_realm());
    let record = expect_ok(block_on(realm.eval(
        r#"
        local record = freya.jobs.status("job:7")
        return {
            state = record.state,
            job_id = record.job_id,
            code = record.error.code,
            message = record.error.message,
        }
        "#,
        "@test/jobs-status",
        jobs_context(),
    )));
    assert_eq!(
        record.get("state"),
        Some(&HostValue::String("failed".to_owned()))
    );
    assert_eq!(
        record.get("job_id"),
        Some(&HostValue::String("job:7".to_owned()))
    );
    assert_eq!(
        record.get("code"),
        Some(&HostValue::String("CALLBACK_FAILED".to_owned()))
    );
    assert_eq!(
        record.get("message"),
        Some(&HostValue::String("boom".to_owned()))
    );
    match lock(&dispatcher.status_calls).first() {
        Some((job_id, context)) => {
            assert_eq!(*job_id, 7);
            assert_eq!(context.instance_id(), Some("freya.instance.jobs"));
        }
        None => panic!("no status call was recorded"),
    }

    let cancelled = expect_ok(block_on(realm.eval(
        "return freya.jobs.cancel('job:7')",
        "@test/jobs-cancel",
        jobs_context(),
    )));
    assert_eq!(cancelled, HostValue::Bool(true));
    assert_eq!(
        lock(&dispatcher.cancel_calls)
            .first()
            .map(|(job_id, _)| *job_id),
        Some(7)
    );

    let listed = expect_ok(block_on(realm.eval(
        "local jobs = freya.jobs.list(); return { count = #jobs, state = jobs[1].state }",
        "@test/jobs-list",
        jobs_context(),
    )));
    assert_eq!(listed.get("count"), Some(&HostValue::Integer(1)));
    assert_eq!(
        listed.get("state"),
        Some(&HostValue::String("running".to_owned()))
    );
    assert_eq!(lock(&dispatcher.list_calls).len(), 1);
    realm.shutdown();
}

#[test]
fn wait_suspends_a_tracked_task_resumes_once_and_maps_cancellation() {
    let (host, dispatcher) = controlled_host();
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        results = {}
        freya.async.spawn(function()
            results.before = "suspended"
            local ok, record = pcall(function()
                return freya.jobs.wait("job:7")
            end)
            results.ok = ok
            if ok then
                results.state = record.state
                if record.error then
                    results.code = record.error.code
                end
            else
                results.error = record
            end
            results.after = "resumed"
        end)
        return true
        "#,
        "@test/jobs-wait",
        jobs_context(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let suspended = expect_ok(block_on(realm.eval(
        "return results.before",
        "@test/jobs-wait-before",
        CallContext::new(),
    )));
    assert_eq!(suspended, HostValue::String("suspended".to_owned()));

    let recorded = dispatcher.take_wait();
    assert_eq!(recorded.job_id, 7);
    assert_eq!(recorded.context.instance_id(), Some("freya.instance.jobs"));
    assert!(!recorded.continuation.is_settled());
    let record = receipt_value("job:7", "succeeded", "answer");
    assert!(recorded.continuation.complete(record));
    assert!(!recorded.continuation.complete(HostValue::Null));

    let results = expect_ok(block_on(realm.eval(
        "return results",
        "@test/jobs-wait-results",
        CallContext::new(),
    )));
    assert_eq!(results.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        results.get("state"),
        Some(&HostValue::String("succeeded".to_owned()))
    );
    assert_eq!(
        results.get("after"),
        Some(&HostValue::String("resumed".to_owned()))
    );

    // A cancelled job wait fails the tracked task with the structured
    // JOB_CANCELLED error instead of resuming with a record.
    expect_ok(block_on(realm.eval(
        r#"
        freya.async.spawn(function()
            local ok, error = pcall(function()
                return freya.jobs.wait("job:7")
            end)
            cancel_results = { ok = ok, error = tostring(error) }
        end)
        return true
        "#,
        "@test/jobs-wait-cancel",
        jobs_context(),
    )));
    let recorded = dispatcher.take_wait();
    assert!(recorded.continuation.fail(LuaHostError::new(
        LuaHostErrorCode::JobCancelled,
        "the job was cancelled before it produced a result",
    )));
    let cancel_results = expect_ok(block_on(realm.eval(
        "return cancel_results",
        "@test/jobs-wait-cancel-results",
        CallContext::new(),
    )));
    assert_eq!(cancel_results.get("ok"), Some(&HostValue::Bool(false)));
    match cancel_results.get("error") {
        Some(HostValue::String(text)) => assert!(text.contains("JOB_CANCELLED"), "{text}"),
        other => panic!("expected a structured error string, got {other:?}"),
    }
    realm.shutdown();
}

#[test]
fn wait_outside_a_task_and_malformed_job_inputs_are_rejected() {
    let (host, dispatcher) = controlled_host();
    let realm = expect_ok(host.start_realm());

    let outside = expect_err(block_on(realm.eval(
        "return freya.jobs.wait('job:7')",
        "@test/jobs-wait-outside-task",
        jobs_context(),
    )));
    assert_eq!(outside.code(), LuaHostErrorCode::AsyncState);
    assert!(lock(&dispatcher.waits).is_empty());

    let bad_specs = [
        "freya.jobs.submit('not a table')",
        "freya.jobs.submit({ label = 'x' })",
        "freya.jobs.submit({ label = '', run = function() end })",
        "freya.jobs.submit({ label = 'x', run = 'not a function' })",
        "freya.jobs.submit({ label = 'x', run = function() end, token = 'forged' })",
        "freya.jobs.submit({ label = 'x', run = function() end, job_id = 'job:1' })",
    ];
    for source in bad_specs {
        let error = expect_err(block_on(realm.eval(
            source,
            "@test/jobs-bad-spec",
            jobs_context(),
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "`{source}` must be rejected as invalid"
        );
    }
    let malformed_label = expect_err(block_on(realm.eval(
        "return freya.jobs.submit({ label = string.rep('x', 129), run = function() end })",
        "@test/jobs-long-label",
        jobs_context(),
    )));
    assert_eq!(malformed_label.code(), LuaHostErrorCode::ValueInvalid);
    assert!(lock(&dispatcher.submits).is_empty());

    for source in [
        "return freya.jobs.status('not-a-job')",
        "return freya.jobs.status('job:0')",
        "return freya.jobs.cancel(42)",
        "return freya.jobs.status('job:-1')",
    ] {
        let error = expect_err(block_on(realm.eval(
            source,
            "@test/jobs-bad-id",
            jobs_context(),
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "`{source}` must be rejected as an invalid job id"
        );
    }
    realm.shutdown();
}

#[test]
fn the_jobs_module_is_immutable_and_absent_defaults_report_host_unavailable() {
    let (host, _dispatcher) = controlled_host();
    let realm = expect_ok(host.start_realm());
    for source in [
        "freya.jobs.submit = function() end",
        "freya.jobs = {}",
        "freya.jobs.new_field = 1",
    ] {
        let error = expect_err(block_on(realm.eval(
            source,
            "@test/jobs-immutable",
            jobs_context(),
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "`{source}` must be read-only"
        );
    }
    let still_callable = expect_ok(block_on(realm.eval(
        "return type(freya.jobs.submit) == 'function' and type(freya.jobs.wait) == 'function'",
        "@test/jobs-still-callable",
        CallContext::new(),
    )));
    assert_eq!(still_callable, HostValue::Bool(true));
    realm.shutdown();

    // The trait defaults report HOST_UNAVAILABLE for every job operation.
    let default_host = LuaHost::new(test_dispatcher());
    let default_realm = expect_ok(default_host.start_realm());
    for source in [
        "return freya.jobs.submit({ label = 'x', run = function() end })",
        "return freya.jobs.status('job:1')",
        "return freya.jobs.cancel('job:1')",
        "return freya.jobs.list()",
    ] {
        let error = expect_err(block_on(default_realm.eval(
            source,
            "@test/jobs-default",
            jobs_context(),
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::HostUnavailable,
            "`{source}` must report HOST_UNAVAILABLE"
        );
    }
    let wait_value = expect_ok(block_on(default_realm.eval(
        r#"
        wait_results = {}
        freya.async.spawn(function()
            local ok, error = pcall(function()
                return freya.jobs.wait("job:1")
            end)
            wait_results.ok = ok
            wait_results.error = tostring(error)
        end)
        return true
        "#,
        "@test/jobs-default-wait",
        jobs_context(),
    )));
    assert_eq!(wait_value, HostValue::Bool(true));
    let results = expect_ok(block_on(default_realm.eval(
        "return wait_results",
        "@test/jobs-default-wait-results",
        CallContext::new(),
    )));
    assert_eq!(results.get("ok"), Some(&HostValue::Bool(false)));
    match results.get("error") {
        Some(HostValue::String(text)) => assert!(text.contains("HOST_UNAVAILABLE"), "{text}"),
        other => panic!("expected a HOST_UNAVAILABLE error, got {other:?}"),
    }
    default_realm.shutdown();
}

#[test]
fn releasing_a_job_callback_removes_it_from_the_realm_registry() {
    let (host, dispatcher) = controlled_host();
    let realm = expect_ok(host.start_realm());
    expect_ok(block_on(realm.eval(
        r#"
        freya.jobs.submit({
            label = "one-shot",
            run = function() return "ok" end
        })
        "#,
        "@test/jobs-release-submit",
        jobs_context(),
    )));
    let callback = dispatcher.take_submit().request.callback;
    expect_ok(realm.release_callback(callback));
    // Releasing again is a no-op.
    expect_ok(realm.release_callback(callback));
    let error = expect_err(block_on(realm.call_callback(
        callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::CallbackNotFound);
    realm.shutdown();
}
