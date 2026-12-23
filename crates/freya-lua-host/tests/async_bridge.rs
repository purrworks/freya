//! Tracked coroutine continuations and the `freya.async` Lua SDK.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use freya_lua_host::{
    CallContext, HostContinuation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue,
    LuaHost, LuaHostError, LuaHostErrorCode, PackageSource, RealmLimits,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

struct TimerSlot {
    delay_ms: u64,
    continuation: HostContinuation,
    context: CallContext,
}

#[derive(Default)]
struct ControlledState {
    timers: VecDeque<TimerSlot>,
}

struct ControlledDispatcher {
    state: Mutex<ControlledState>,
    changed: Condvar,
}

impl ControlledDispatcher {
    fn new() -> Self {
        Self {
            state: Mutex::new(ControlledState::default()),
            changed: Condvar::new(),
        }
    }

    fn take_timer(&self) -> TimerSlot {
        let mut state = lock(&self.state);
        loop {
            if let Some(timer) = state.timers.pop_front() {
                return timer;
            }
            let (next, timeout) = match self.changed.wait_timeout(state, Duration::from_secs(5)) {
                Ok(result) => result,
                Err(poisoned) => poisoned.into_inner(),
            };
            state = next;
            if timeout.timed_out() && state.timers.is_empty() {
                panic!("no timer request arrived before the timeout");
            }
        }
    }
}

impl HostDispatcher for ControlledDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the controlled dispatcher has no model provider",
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
            "the controlled dispatcher has no tool registry",
        ))
    }

    fn schedule_timer(
        &self,
        delay_ms: u64,
        continuation: HostContinuation,
        context: &CallContext,
    ) -> Result<(), LuaHostError> {
        let mut state = lock(&self.state);
        state.timers.push_back(TimerSlot {
            delay_ms,
            continuation,
            context: context.clone(),
        });
        self.changed.notify_all();
        Ok(())
    }
}

struct ImmediateTimerDispatcher;

impl HostDispatcher for ImmediateTimerDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the immediate timer dispatcher has no model provider",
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
            "the immediate timer dispatcher has no tools",
        ))
    }

    fn schedule_timer(
        &self,
        _delay_ms: u64,
        continuation: HostContinuation,
        _context: &CallContext,
    ) -> Result<(), LuaHostError> {
        let _settled = continuation.complete(HostValue::Null);
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn controlled_host(limits: RealmLimits) -> (LuaHost, Arc<ControlledDispatcher>) {
    let dispatcher = Arc::new(ControlledDispatcher::new());
    let host = expect_ok(LuaHost::with_limits(dispatcher.clone(), limits));
    (host, dispatcher)
}

fn host_with(limits: RealmLimits) -> LuaHost {
    expect_ok(LuaHost::with_limits(test_dispatcher(), limits))
}

#[test]
fn tasks_spawn_join_and_return_multiple_values() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        log = {}
        local task = freya.async.spawn(function(a, b)
            log[#log + 1] = a
            return a + b, "sum"
        end, 2, 3)
        freya.async.spawn(function()
            local sum, label = task:join()
            log[#log + 1] = sum
            log[#log + 1] = label
            log[#log + 1] = task:status()
        end)
        return true
        "#,
        "@test/async-spawn",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));

    let log = expect_ok(block_on(realm.eval(
        "return log",
        "@test/async-log",
        CallContext::new(),
    )));
    assert_eq!(
        log,
        HostValue::Array(vec![
            HostValue::Integer(2),
            HostValue::Integer(5),
            HostValue::String("sum".to_owned()),
            HostValue::String("finished".to_owned()),
        ])
    );
    realm.shutdown();
}

#[test]
fn awaiting_outside_a_task_and_forged_handles_are_rejected() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());

    let error = expect_err(block_on(realm.eval(
        "return freya.async.join({})",
        "@test/async-forged-join",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

    let error = expect_err(block_on(realm.eval(
        "return freya.async.cancel({})",
        "@test/async-forged-cancel",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

    let error = expect_err(block_on(realm.eval(
        "return freya.async.sleep(5)",
        "@test/async-sleep-outside",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::AsyncState);

    let error = expect_err(block_on(realm.eval(
        "return freya.async.stream({ nope = true })",
        "@test/async-stream-option",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

    let error = expect_err(block_on(realm.eval(
        r#"
        local task = freya.async.spawn(function() return 1 end)
        return task:join()
        "#,
        "@test/async-join-outside",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::AsyncState);

    let error = expect_err(block_on(realm.eval(
        r#"
        local task = freya.async.spawn(function() return 1 end)
        local join = task.join
        return join({})
        "#,
        "@test/async-stolen-method",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

    let error = expect_err(block_on(realm.eval(
        r#"
        local stream = freya.async.stream({})
        local push = stream.push
        return push({}, 1)
        "#,
        "@test/async-stolen-stream-method",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

    let error = expect_err(block_on(realm.eval(
        r#"
        return freya.async.spawn(function() return 1 end)
        "#,
        "@test/async-task-boundary",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

    let error = expect_err(block_on(realm.eval(
        r#"
        return freya.async.stream({})
        "#,
        "@test/async-stream-boundary",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

    realm.shutdown();
}

#[test]
fn a_task_cannot_join_itself() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        local task
        task = freya.async.spawn(function()
            return task:join()
        end)
        self_join_task = task
        return true
        "#,
        "@test/async-self-join",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let status = expect_ok(block_on(realm.eval(
        "return self_join_task:status()",
        "@test/async-self-join-status",
        CallContext::new(),
    )));
    assert_eq!(status, HostValue::String("failed".to_owned()));
    realm.shutdown();
}

#[test]
fn sleep_waits_for_a_host_timer_and_resumes_once() {
    let (host, dispatcher) = controlled_host(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new().with_plugin("pkg.async");
    let value = expect_ok(block_on(realm.eval(
        r#"
        order = {}
        freya.async.spawn(function()
            order[#order + 1] = "before"
            freya.async.sleep(25)
            order[#order + 1] = "after"
        end)
        return true
        "#,
        "@test/async-sleep",
        context,
    )));
    assert_eq!(value, HostValue::Bool(true));

    let timer = dispatcher.take_timer();
    assert_eq!(timer.delay_ms, 25);
    assert_eq!(timer.context.plugin_id(), Some("pkg.async"));
    assert!(!timer.continuation.is_settled());
    let before = expect_ok(block_on(realm.eval(
        "return order",
        "@test/async-sleep-before",
        CallContext::new(),
    )));
    assert_eq!(
        before,
        HostValue::Array(vec![HostValue::String("before".to_owned())])
    );

    assert!(timer.continuation.complete(HostValue::Null));
    assert!(!timer.continuation.complete(HostValue::Null));
    assert!(!timer
        .continuation
        .fail(LuaHostError::new(LuaHostErrorCode::HostFailed, "late")));
    assert!(!timer.continuation.cancel());

    let after = expect_ok(block_on(realm.eval(
        "return order",
        "@test/async-sleep-after",
        CallContext::new(),
    )));
    assert_eq!(
        after,
        HostValue::Array(vec![
            HostValue::String("before".to_owned()),
            HostValue::String("after".to_owned()),
        ])
    );
    realm.shutdown();
}

#[test]
fn host_completion_resumes_the_right_coroutine_once_out_of_order() {
    let (host, dispatcher) = controlled_host(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        order = {}
        resumes = { a = 0, b = 0 }
        freya.async.spawn(function()
            order[#order + 1] = "a-wait"
            freya.async.sleep(1)
            resumes.a = resumes.a + 1
            order[#order + 1] = "a-done"
        end)
        freya.async.spawn(function()
            order[#order + 1] = "b-wait"
            freya.async.sleep(2)
            resumes.b = resumes.b + 1
            order[#order + 1] = "b-done"
        end)
        return true
        "#,
        "@test/async-order",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));

    let timer_a = dispatcher.take_timer();
    let timer_b = dispatcher.take_timer();
    assert_eq!(timer_a.delay_ms, 1);
    assert_eq!(timer_b.delay_ms, 2);

    assert!(timer_b.continuation.complete(HostValue::Null));
    assert!(!timer_b.continuation.complete(HostValue::Null));
    let after_b = expect_ok(block_on(realm.eval(
        "return order",
        "@test/async-order-after-b",
        CallContext::new(),
    )));
    assert_eq!(
        after_b,
        HostValue::Array(vec![
            HostValue::String("a-wait".to_owned()),
            HostValue::String("b-wait".to_owned()),
            HostValue::String("b-done".to_owned()),
        ])
    );

    assert!(timer_a.continuation.complete(HostValue::Null));
    assert!(!timer_a.continuation.complete(HostValue::Null));
    let final_state = expect_ok(block_on(realm.eval(
        r#"
        return {
            order = order,
            a = resumes.a,
            b = resumes.b,
        }
        "#,
        "@test/async-order-final",
        CallContext::new(),
    )));
    assert_eq!(
        final_state.get("order"),
        Some(&HostValue::Array(vec![
            HostValue::String("a-wait".to_owned()),
            HostValue::String("b-wait".to_owned()),
            HostValue::String("b-done".to_owned()),
            HostValue::String("a-done".to_owned()),
        ]))
    );
    assert_eq!(final_state.get("a"), Some(&HostValue::Integer(1)));
    assert_eq!(final_state.get("b"), Some(&HostValue::Integer(1)));
    realm.shutdown();
}

#[test]
fn host_failure_resumes_waiting_task_with_a_structured_error() {
    let (host, dispatcher) = controlled_host(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        result = {}
        local worker = freya.async.spawn(function()
            freya.async.sleep(10)
            result.worker = "unexpected"
        end)
        worker_handle = worker
        freya.async.spawn(function()
            local ok, err = pcall(function() return worker:join() end)
            result.ok = ok
            result.error = tostring(err)
        end)
        return true
        "#,
        "@test/async-host-failure",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));

    let timer = dispatcher.take_timer();
    assert_eq!(timer.delay_ms, 10);
    assert!(timer.continuation.fail(LuaHostError::new(
        LuaHostErrorCode::HostFailed,
        "model exploded"
    )));

    let result = expect_ok(block_on(realm.eval(
        "return result",
        "@test/async-host-failure-result",
        CallContext::new(),
    )));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    let message = match result.get("error").and_then(HostValue::as_str) {
        Some(message) => message,
        None => panic!("the failure message was lost: {result:?}"),
    };
    assert!(
        message.contains("[HOST_FAILED]") && message.contains("model exploded"),
        "the structured failure code was lost: {message}"
    );
    assert_eq!(result.get("worker"), None);
    let status = expect_ok(block_on(realm.eval(
        "return worker_handle:status()",
        "@test/async-host-failure-status",
        CallContext::new(),
    )));
    assert_eq!(status, HostValue::String("failed".to_owned()));
    realm.shutdown();
}

#[test]
fn host_cancellation_resumes_waiting_task_with_cancelled() {
    let (host, dispatcher) = controlled_host(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        result = {}
        local worker = freya.async.spawn(function()
            freya.async.sleep(10)
        end)
        freya.async.spawn(function()
            local ok, err = pcall(function() return worker:join() end)
            result.ok = ok
            result.error = tostring(err)
        end)
        return true
        "#,
        "@test/async-host-cancel",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));

    let timer = dispatcher.take_timer();
    assert!(timer.continuation.cancel());
    assert!(!timer.continuation.cancel());
    assert!(!timer.continuation.complete(HostValue::Null));

    let result = expect_ok(block_on(realm.eval(
        "return result",
        "@test/async-host-cancel-result",
        CallContext::new(),
    )));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    let message = match result.get("error").and_then(HostValue::as_str) {
        Some(message) => message,
        None => panic!("the cancellation message was lost: {result:?}"),
    };
    assert!(
        message.contains("[CANCELLED]"),
        "the cancellation code was lost: {message}"
    );
    realm.shutdown();
}

#[test]
fn task_cancel_wakes_a_sleeping_task_and_its_joiners_with_cancelled() {
    let (host, dispatcher) = controlled_host(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        result = {}
        local worker = freya.async.spawn(function()
            freya.async.sleep(50)
            result.worker = "unexpected"
        end)
        worker_handle = worker
        freya.async.spawn(function()
            local ok, err = pcall(function() return worker:join() end)
            result.ok = ok
            result.error = tostring(err)
            result.joined = true
        end)
        return true
        "#,
        "@test/async-task-cancel",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));

    let timer = dispatcher.take_timer();
    assert!(!timer.continuation.is_settled());
    let cancelled = expect_ok(block_on(realm.eval(
        "return worker_handle:cancel()",
        "@test/async-task-cancel-call",
        CallContext::new(),
    )));
    assert_eq!(cancelled, HostValue::Bool(true));
    assert!(timer.continuation.is_settled());
    assert!(!timer.continuation.complete(HostValue::Null));

    let again = expect_ok(block_on(realm.eval(
        "return worker_handle:cancel()",
        "@test/async-task-cancel-again",
        CallContext::new(),
    )));
    assert_eq!(again, HostValue::Bool(false));

    let result = expect_ok(block_on(realm.eval(
        "return result",
        "@test/async-task-cancel-result",
        CallContext::new(),
    )));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(result.get("joined"), Some(&HostValue::Bool(true)));
    assert_eq!(result.get("worker"), None);
    let message = match result.get("error").and_then(HostValue::as_str) {
        Some(message) => message,
        None => panic!("the cancellation message was lost: {result:?}"),
    };
    assert!(
        message.contains("[CANCELLED]"),
        "the cancellation code was lost: {message}"
    );
    let status = expect_ok(block_on(realm.eval(
        "return worker_handle:status()",
        "@test/async-task-cancel-status",
        CallContext::new(),
    )));
    assert_eq!(status, HostValue::String("cancelled".to_owned()));
    realm.shutdown();
}

#[test]
fn resumption_after_realm_shutdown_is_ignored_and_the_continuation_settles() {
    let (host, dispatcher) = controlled_host(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        freya.async.spawn(function()
            freya.async.sleep(100)
        end)
        return true
        "#,
        "@test/async-shutdown",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let timer = dispatcher.take_timer();
    assert!(!timer.continuation.is_settled());

    realm.shutdown();
    assert!(realm.is_closed());
    assert!(timer.continuation.is_settled());
    assert!(!timer.continuation.complete(HostValue::Null));
    assert!(!timer.continuation.fail(LuaHostError::new(
        LuaHostErrorCode::HostFailed,
        "after close"
    )));
    assert!(!timer.continuation.cancel());
}

#[test]
fn closing_a_realm_rejects_a_host_completion_before_cleanup() {
    let (host, dispatcher) = controlled_host(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        freya.async.spawn(function()
            freya.async.sleep(100)
        end)
        return true
        "#,
        "@test/async-close-completion",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let timer = dispatcher.take_timer();

    realm.close();
    assert!(!timer.continuation.complete(HostValue::Null));
    realm.shutdown();
    assert!(timer.continuation.is_settled());
}

#[test]
fn closing_a_stream_wakes_a_waiting_consumer_with_end() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        stream = freya.async.stream({})
        consumer_done = false
        consumer_value = "unset"
        consumer = freya.async.spawn(function()
            consumer_value = stream:next()
            consumer_done = true
        end)
        return true
        "#,
        "@test/async-stream-close-consumer",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let closed = expect_ok(block_on(realm.eval(
        "return stream:close()",
        "@test/async-stream-close",
        CallContext::new(),
    )));
    assert_eq!(closed, HostValue::Bool(true));
    let state = expect_ok(block_on(realm.eval(
        "return { done = consumer_done, value = consumer_value, status = consumer:status() }",
        "@test/async-stream-close-state",
        CallContext::new(),
    )));
    assert_eq!(state.get("done"), Some(&HostValue::Bool(true)));
    assert_eq!(state.get("value"), None);
    assert_eq!(
        state.get("status"),
        Some(&HostValue::String("finished".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn cancelling_a_task_waiting_on_stream_backpressure_cleans_its_waiter() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        stream = freya.async.stream({ capacity = 1 })
        stream:push(1)
        backpressured_after = false
        backpressured = freya.async.spawn(function()
            stream:push(2)
            backpressured_after = true
        end)
        return true
        "#,
        "@test/async-stream-cancel",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let cancelled = expect_ok(block_on(realm.eval(
        "return backpressured:cancel()",
        "@test/async-stream-cancel-call",
        CallContext::new(),
    )));
    assert_eq!(cancelled, HostValue::Bool(true));
    let state = expect_ok(block_on(realm.eval(
        r#"
        local first = stream:next()
        local closed = stream:close()
        return {
            first = first,
            closed = closed,
            ended = stream:next(),
            after = backpressured_after,
            status = backpressured:status(),
        }
        "#,
        "@test/async-stream-cancel-state",
        CallContext::new(),
    )));
    assert_eq!(state.get("first"), Some(&HostValue::Integer(1)));
    assert_eq!(state.get("closed"), Some(&HostValue::Bool(true)));
    assert_eq!(state.get("ended"), None);
    assert_eq!(state.get("after"), Some(&HostValue::Bool(false)));
    assert_eq!(
        state.get("status"),
        Some(&HostValue::String("cancelled".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn cancelling_a_pending_task_never_runs_it() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        ran = false
        pending = freya.async.spawn(function()
            ran = true
        end)
        cancelled = pending:cancel()
        return true
        "#,
        "@test/async-pending-cancel",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let state = expect_ok(block_on(realm.eval(
        "return { ran = ran, cancelled = cancelled, status = pending:status() }",
        "@test/async-pending-cancel-state",
        CallContext::new(),
    )));
    assert_eq!(state.get("ran"), Some(&HostValue::Bool(false)));
    assert_eq!(state.get("cancelled"), Some(&HostValue::Bool(true)));
    assert_eq!(
        state.get("status"),
        Some(&HostValue::String("cancelled".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn the_default_dispatcher_reports_timers_unavailable_structurally() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        result = {}
        freya.async.spawn(function()
            local ok, err = pcall(function() freya.async.sleep(5) end)
            result.ok = ok
            result.error = tostring(err)
        end)
        return true
        "#,
        "@test/async-default-timer",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let result = expect_ok(block_on(realm.eval(
        "return result",
        "@test/async-default-timer-result",
        CallContext::new(),
    )));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    let message = match result.get("error").and_then(HostValue::as_str) {
        Some(message) => message,
        None => panic!("the unavailable message was lost: {result:?}"),
    };
    assert!(
        message.contains("[HOST_UNAVAILABLE]"),
        "the unavailable code was lost: {message}"
    );
    realm.shutdown();
}

#[test]
fn a_runaway_task_hits_the_instruction_limit_without_wedging_or_touching_other_realms() {
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 20_000,
        instruction_check_interval: 200,
        queue_capacity: 8,
        ..RealmLimits::default()
    };
    let host = host_with(limits);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        r#"
        freya.async.spawn(function()
            while true do end
        end)
        return true
        "#,
        "@test/async-runaway",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::InstructionLimit);
    assert!(realm.is_failed());
    realm.shutdown();

    let other = expect_ok(host.start_realm());
    let value = expect_ok(block_on(other.eval(
        "return 11",
        "@test/async-runaway-other",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(11));
    other.shutdown();
}

#[test]
fn a_task_cannot_swallow_the_instruction_limit_with_pcall() {
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 5_000,
        instruction_check_interval: 100,
        queue_capacity: 8,
        ..RealmLimits::default()
    };
    let host = host_with(limits);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        r#"
        freya.async.spawn(function()
            while true do
                pcall(function()
                    local x = 0
                    for i = 1, 1000 do x = x + i end
                end)
            end
        end)
        return true
        "#,
        "@test/async-pcall-loop",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::InstructionLimit);
    assert!(realm.is_failed());
    realm.shutdown();
}

#[test]
fn pcall_cannot_swallow_the_instruction_limit_in_a_main_chunk() {
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 5_000,
        instruction_check_interval: 100,
        queue_capacity: 8,
        ..RealmLimits::default()
    };
    let host = host_with(limits);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        r#"
        while true do
            pcall(function()
                local x = 0
                for i = 1, 1000 do x = x + i end
            end)
        end
        "#,
        "@test/pcall-loop",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::InstructionLimit);
    assert!(realm.is_failed());
    realm.shutdown();

    let other = expect_ok(host.start_realm());
    let value = expect_ok(block_on(other.eval(
        "return 6",
        "@test/pcall-loop-other",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(6));
    other.shutdown();
}

#[test]
fn concurrent_tasks_share_the_realm_instruction_budget() {
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 4_000,
        instruction_check_interval: 100,
        queue_capacity: 8,
        ..RealmLimits::default()
    };
    let dispatcher = Arc::new(ImmediateTimerDispatcher);
    let host = expect_ok(LuaHost::with_limits(dispatcher, limits));
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        r#"
        freya.async.spawn(function()
            while true do freya.async.sleep(1) end
        end)
        freya.async.spawn(function()
            while true do freya.async.sleep(2) end
        end)
        return true
        "#,
        "@test/async-shared-budget",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::InstructionLimit);
    assert!(realm.is_failed());
    realm.shutdown();

    let other = expect_ok(host.start_realm());
    let value = expect_ok(block_on(other.eval(
        "return 5",
        "@test/async-shared-budget-other",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(5));
    other.shutdown();
}

#[test]
fn a_memory_hungry_task_hits_the_memory_limit() {
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 100_000_000,
        ..RealmLimits::default()
    };
    let host = host_with(limits);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        r#"
        freya.async.spawn(function()
            local t = {}
            for i = 1, 1000000 do t[i] = { i } end
            return #t
        end)
        return true
        "#,
        "@test/async-memory",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::MemoryLimit);
    assert!(realm.is_failed());
    realm.shutdown();

    let other = expect_ok(host.start_realm());
    let value = expect_ok(block_on(other.eval(
        "return 3",
        "@test/async-memory-other",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(3));
    other.shutdown();
}

#[test]
fn streams_apply_backpressure_and_preserve_order() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        log = {}
        local stream = freya.async.stream({ capacity = 1 })
        freya.async.spawn(function()
            for i = 1, 3 do
                log[#log + 1] = "p" .. i
                stream:push(i)
            end
            stream:close()
        end)
        freya.async.spawn(function()
            for item in stream:iter() do
                log[#log + 1] = "c" .. item
            end
            log[#log + 1] = "done"
        end)
        return true
        "#,
        "@test/async-stream",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let log = expect_ok(block_on(realm.eval(
        "return log",
        "@test/async-stream-log",
        CallContext::new(),
    )));
    assert_eq!(
        log,
        HostValue::Array(vec![
            HostValue::String("p1".to_owned()),
            HostValue::String("p2".to_owned()),
            HostValue::String("c1".to_owned()),
            HostValue::String("c2".to_owned()),
            HostValue::String("p3".to_owned()),
            HostValue::String("c3".to_owned()),
            HostValue::String("done".to_owned()),
        ])
    );
    realm.shutdown();
}

#[test]
fn streams_report_closed_and_full_structured_errors() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let result = expect_ok(block_on(realm.eval(
        r#"
        local stream = freya.async.stream({ capacity = 1 })
        local first = stream:push(7)
        local ok_full, err_full = pcall(function() stream:push(8) end)
        local closed = stream:close()
        local closed_again = stream:close()
        local ok_closed, err_closed = pcall(function() stream:push(9) end)
        local remaining = stream:next()
        local ended = stream:next()
        return {
            first = first,
            ok_full = ok_full,
            full = tostring(err_full),
            closed = closed,
            closed_again = closed_again,
            ok_closed = ok_closed,
            closed_error = tostring(err_closed),
            is_closed = stream:is_closed(),
            remaining = remaining,
            ended = ended,
        }
        "#,
        "@test/async-stream-errors",
        CallContext::new(),
    )));
    assert_eq!(result.get("first"), Some(&HostValue::Bool(true)));
    assert_eq!(result.get("ok_full"), Some(&HostValue::Bool(false)));
    let full = result.get("full").and_then(HostValue::as_str).unwrap_or("");
    assert!(
        full.contains("[QUEUE_FULL]"),
        "the full error code was lost: {full}"
    );
    assert_eq!(result.get("closed"), Some(&HostValue::Bool(true)));
    assert_eq!(result.get("closed_again"), Some(&HostValue::Bool(false)));
    assert_eq!(result.get("ok_closed"), Some(&HostValue::Bool(false)));
    let closed = result
        .get("closed_error")
        .and_then(HostValue::as_str)
        .unwrap_or("");
    assert!(
        closed.contains("[STREAM_CLOSED]"),
        "the closed error code was lost: {closed}"
    );
    assert_eq!(result.get("is_closed"), Some(&HostValue::Bool(true)));
    assert_eq!(result.get("remaining"), Some(&HostValue::Integer(7)));
    assert_eq!(result.get("ended"), None);
    realm.shutdown();
}

#[test]
fn a_realm_with_a_stream_waiting_task_closes_promptly() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        stream = freya.async.stream({})
        freya.async.spawn(function()
            return stream:next()
        end)
        return true
        "#,
        "@test/async-stream-shutdown",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let (done, wait) = std::sync::mpsc::channel();
    let closer = realm.clone();
    let worker = std::thread::spawn(move || {
        closer.shutdown();
        let _sent = done.send(());
    });
    let closed = wait.recv_timeout(Duration::from_secs(5));
    assert!(closed.is_ok(), "realm shutdown blocked on a waiting task");
    let _joined = worker.join();
    assert!(realm.is_closed());
}

#[test]
fn a_failed_load_rolls_back_spawned_tasks_and_streams() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.load(
        &PackageSource::inline(
            r#"
            ran = false
            failed_task = freya.async.spawn(function()
                ran = true
            end)
            failed_stream = freya.async.stream({})
            error("setup failed")
            "#,
            "@test/failed-load",
        ),
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::PackageInvalid);

    let state = expect_ok(block_on(realm.eval(
        "return { ran = ran, status = failed_task:status(), closed = failed_stream:is_closed() }",
        "@test/failed-load-state",
        CallContext::new(),
    )));
    assert_eq!(state.get("ran"), Some(&HostValue::Bool(false)));
    assert_eq!(
        state.get("status"),
        Some(&HostValue::String("cancelled".to_owned()))
    );
    assert_eq!(state.get("closed"), Some(&HostValue::Bool(true)));
    realm.shutdown();
}

#[test]
fn task_and_stream_limits_are_bounded() {
    let limits = RealmLimits {
        max_tasks: 2,
        max_streams: 1,
        max_stream_items: 2,
        ..RealmLimits::default()
    };
    let host = host_with(limits);
    let realm = expect_ok(host.start_realm());

    let error = expect_err(block_on(realm.eval(
        r#"
        for i = 1, 3 do
            freya.async.spawn(function() return i end)
        end
        "#,
        "@test/async-task-limit",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::QueueFull);

    let error = expect_err(block_on(realm.eval(
        "return freya.async.stream({ capacity = 3 })",
        "@test/async-stream-capacity",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);

    let error = expect_err(block_on(realm.eval(
        "return freya.async.stream({ capacity = 0 })",
        "@test/async-stream-zero-capacity",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

    let open = expect_ok(block_on(realm.eval(
        "open_stream = freya.async.stream({ capacity = 2 }); return true",
        "@test/async-stream-open",
        CallContext::new(),
    )));
    assert_eq!(open, HostValue::Bool(true));

    let error = expect_err(block_on(realm.eval(
        "return freya.async.stream({})",
        "@test/async-stream-limit",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::QueueFull);

    let closed = expect_ok(block_on(realm.eval(
        "return open_stream:close()",
        "@test/async-stream-close",
        CallContext::new(),
    )));
    assert_eq!(closed, HostValue::Bool(true));

    let reopened = expect_ok(block_on(realm.eval(
        "return freya.async.stream({}) ~= nil",
        "@test/async-stream-reopen",
        CallContext::new(),
    )));
    assert_eq!(reopened, HostValue::Bool(true));
    realm.shutdown();
}

#[test]
fn freya_async_is_immutable_and_task_results_survive_completion() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        local ok_assignment, err_assignment = pcall(function()
            freya.async.sleep = function() end
        end)
        local ok_new, err_new = pcall(function()
            freya.async.extra = true
        end)
        local ok_parent, err_parent = pcall(function()
            freya.async = {}
        end)
        return {
            ok_assignment = ok_assignment,
            assignment = tostring(err_assignment),
            ok_new = ok_new,
            new_field = tostring(err_new),
            ok_parent = ok_parent,
            parent = tostring(err_parent),
            metatable = getmetatable(freya.async),
            sleep_type = type(freya.async.sleep),
            spawn_type = type(freya.async.spawn),
        }
        "#,
        "@test/async-immutable",
        CallContext::new(),
    )));
    assert_eq!(value.get("ok_assignment"), Some(&HostValue::Bool(false)));
    assert_eq!(value.get("ok_new"), Some(&HostValue::Bool(false)));
    assert_eq!(value.get("ok_parent"), Some(&HostValue::Bool(false)));
    for key in ["assignment", "new_field", "parent"] {
        let text = value.get(key).and_then(HostValue::as_str).unwrap_or("");
        assert!(
            text.contains("read-only"),
            "the immutability error was lost for {key}: {text}"
        );
    }
    assert_eq!(
        value.get("metatable"),
        Some(&HostValue::String("freya.async".to_owned()))
    );
    assert_eq!(
        value.get("sleep_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(
        value.get("spawn_type"),
        Some(&HostValue::String("function".to_owned()))
    );

    let spawned = expect_ok(block_on(realm.eval(
        r#"
        finished_task = freya.async.spawn(function()
            return "kept", 42
        end)
        return true
        "#,
        "@test/async-finished-task",
        CallContext::new(),
    )));
    assert_eq!(spawned, HostValue::Bool(true));

    let joined = expect_ok(block_on(realm.eval(
        r#"
        result = {}
        freya.async.spawn(function()
            local label, number = finished_task:join()
            result.label = label
            result.number = number
            result.status = finished_task:status()
        end)
        return true
        "#,
        "@test/async-finished-task-join",
        CallContext::new(),
    )));
    assert_eq!(joined, HostValue::Bool(true));
    let result = expect_ok(block_on(realm.eval(
        "return result",
        "@test/async-finished-task-result",
        CallContext::new(),
    )));
    assert_eq!(
        result.get("label"),
        Some(&HostValue::String("kept".to_owned()))
    );
    assert_eq!(result.get("number"), Some(&HostValue::Integer(42)));
    assert_eq!(
        result.get("status"),
        Some(&HostValue::String("finished".to_owned()))
    );
    realm.shutdown();
}
