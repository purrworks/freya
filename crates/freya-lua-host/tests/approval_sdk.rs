//! The immutable `freya.approval` Lua SDK over the host continuation seam.
//!
//! These tests drive a controlled [`HostDispatcher`] that records each
//! interaction request and settles its continuation from the test thread. They
//! assert the rules the SDK exists to preserve: the request suspends a tracked
//! `freya.async` task without blocking the realm, resumes once with the
//! decision/payload or a structured failure, validates the closed request
//! shape, and never lets Lua supply caller identity.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use freya_lua_host::{
    CallContext, HostContinuation, HostDispatcher, HostInteractionRequest, HostLlmRequest,
    HostLlmResponse, HostValue, LuaHost, LuaHostError, LuaHostErrorCode, RealmLimits,
    RealmTrustMode,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

struct RecordedRequest {
    request: HostInteractionRequest,
    continuation: HostContinuation,
    context: CallContext,
}

struct ApprovalDispatcher {
    requests: Mutex<VecDeque<RecordedRequest>>,
    changed: Condvar,
}

impl ApprovalDispatcher {
    fn new() -> Self {
        Self {
            requests: Mutex::new(VecDeque::new()),
            changed: Condvar::new(),
        }
    }

    fn take_request(&self) -> RecordedRequest {
        let mut requests = lock(&self.requests);
        loop {
            if let Some(request) = requests.pop_front() {
                return request;
            }
            let (next, timeout) = match self.changed.wait_timeout(requests, Duration::from_secs(5))
            {
                Ok(result) => result,
                Err(poisoned) => poisoned.into_inner(),
            };
            requests = next;
            if timeout.timed_out() && requests.is_empty() {
                panic!("no approval request arrived before the timeout");
            }
        }
    }

    fn pending(&self) -> usize {
        lock(&self.requests).len()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl HostDispatcher for ApprovalDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the approval dispatcher has no model provider",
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
            "the approval dispatcher has no tool registry",
        ))
    }

    fn request_interaction(
        &self,
        request: HostInteractionRequest,
        continuation: HostContinuation,
        context: &CallContext,
    ) -> Result<(), LuaHostError> {
        lock(&self.requests).push_back(RecordedRequest {
            request,
            continuation,
            context: context.clone(),
        });
        self.changed.notify_all();
        Ok(())
    }
}

struct RejectingDispatcher {
    error: LuaHostError,
}

impl HostDispatcher for RejectingDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the rejecting dispatcher has no model provider",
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
            "the rejecting dispatcher has no tool registry",
        ))
    }

    fn request_interaction(
        &self,
        _request: HostInteractionRequest,
        _continuation: HostContinuation,
        _context: &CallContext,
    ) -> Result<(), LuaHostError> {
        Err(self.error.clone())
    }
}

fn controlled_host(
    limits: Option<RealmLimits>,
    trust_mode: Option<RealmTrustMode>,
) -> (LuaHost, Arc<ApprovalDispatcher>) {
    let dispatcher = Arc::new(ApprovalDispatcher::new());
    let host = match (limits, trust_mode) {
        (Some(limits), Some(trust_mode)) => {
            expect_ok(LuaHost::with_policy(dispatcher.clone(), limits, trust_mode))
        }
        (Some(limits), None) => expect_ok(LuaHost::with_limits(dispatcher.clone(), limits)),
        (None, Some(trust_mode)) => {
            expect_ok(LuaHost::with_trust_mode(dispatcher.clone(), trust_mode))
        }
        (None, None) => LuaHost::new(dispatcher.clone()),
    };
    (host, dispatcher)
}

fn approval_context() -> CallContext {
    CallContext::new()
        .with_app("approval.app")
        .with_instance("freya.instance.approval")
        .with_run("freya.run.approval")
        .with_plugin("approval.app")
}

fn spawn_requesting_task(source: &str) -> String {
    format!(
        r#"
        results = {{}}
        freya.async.spawn(function()
            results.before = "suspended"
            local ok, reply = pcall(function()
                {source}
            end)
            results.ok = ok
            if ok then
                results.decision = reply.decision
                results.request_id = reply.request_id
                results.payload = reply.payload
            else
                results.error = tostring(reply)
            end
            results.after = "resumed"
        end)
        return true
        "#
    )
}

#[test]
fn approval_request_suspends_resumes_once_and_returns_the_decision_payload() {
    let (host, dispatcher) = controlled_host(None, None);
    let realm = expect_ok(host.start_realm());
    let context = approval_context();
    let value = expect_ok(block_on(realm.eval(
        spawn_requesting_task(
            r#"return freya.approval.request({
                title = "Run search",
                body = "Allow a web search?",
                payload = { tool = "search", limit = 3 }
            })"#,
        ),
        "@test/approval-request",
        context.clone(),
    )));
    assert_eq!(value, HostValue::Bool(true));

    // The task is suspended behind the host continuation, yet the realm owner
    // thread stays schedulable for another command.
    assert_eq!(dispatcher.pending(), 1);
    let ready = expect_ok(block_on(realm.eval(
        "return 41 + 1",
        "@test/approval-realm-usable",
        CallContext::new(),
    )));
    assert_eq!(ready, HostValue::Integer(42));
    let suspended = expect_ok(block_on(realm.eval(
        "return results.before",
        "@test/approval-before",
        CallContext::new(),
    )));
    assert_eq!(suspended, HostValue::String("suspended".to_owned()));

    let recorded = dispatcher.take_request();
    assert_eq!(recorded.request.title, "Run search");
    assert_eq!(
        recorded.request.body.as_deref(),
        Some("Allow a web search?")
    );
    assert_eq!(
        recorded.request.payload,
        HostValue::map([
            ("tool".to_owned(), HostValue::String("search".to_owned())),
            ("limit".to_owned(), HostValue::Integer(3)),
        ])
    );
    assert_eq!(recorded.context.app_id(), Some("approval.app"));
    assert_eq!(
        recorded.context.instance_id(),
        Some("freya.instance.approval")
    );
    assert_eq!(recorded.context.run_id(), Some("freya.run.approval"));
    assert_eq!(recorded.context.plugin_id(), Some("approval.app"));
    assert!(!recorded.continuation.is_settled());

    let reply = HostValue::map([
        (
            "request_id".to_owned(),
            HostValue::String("interaction:7".to_owned()),
        ),
        (
            "decision".to_owned(),
            HostValue::String("approve".to_owned()),
        ),
        (
            "payload".to_owned(),
            HostValue::map([("note".to_owned(), HostValue::String("allowed".to_owned()))]),
        ),
    ]);
    assert!(recorded.continuation.complete(reply));
    assert!(!recorded.continuation.complete(HostValue::Null));
    assert!(!recorded.continuation.fail(LuaHostError::new(
        LuaHostErrorCode::InteractionCancelled,
        "late"
    )));

    let results = expect_ok(block_on(realm.eval(
        "return results",
        "@test/approval-results",
        CallContext::new(),
    )));
    assert_eq!(results.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        results.get("decision"),
        Some(&HostValue::String("approve".to_owned()))
    );
    assert_eq!(
        results.get("request_id"),
        Some(&HostValue::String("interaction:7".to_owned()))
    );
    assert_eq!(
        results.get("payload"),
        Some(&HostValue::map([(
            "note".to_owned(),
            HostValue::String("allowed".to_owned())
        )]))
    );
    assert_eq!(
        results.get("after"),
        Some(&HostValue::String("resumed".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn approval_request_supports_host_trusted_realms_and_deny_cancel_decisions() {
    let (host, dispatcher) = controlled_host(None, Some(RealmTrustMode::HostTrusted));
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        spawn_requesting_task("return freya.approval.request({ title = 'Delete file' })"),
        "@test/approval-trusted",
        approval_context(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let recorded = dispatcher.take_request();
    assert_eq!(recorded.request.title, "Delete file");
    assert_eq!(recorded.request.body, None);
    assert_eq!(recorded.request.payload, HostValue::Null);
    assert!(recorded.continuation.complete(HostValue::map([
        (
            "request_id".to_owned(),
            HostValue::String("interaction:8".to_owned()),
        ),
        (
            "decision".to_owned(),
            HostValue::String("cancel".to_owned())
        ),
        ("payload".to_owned(), HostValue::Null),
    ])));

    let results = expect_ok(block_on(realm.eval(
        "return results",
        "@test/approval-trusted-results",
        CallContext::new(),
    )));
    assert_eq!(results.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        results.get("decision"),
        Some(&HostValue::String("cancel".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn approval_request_outside_a_task_and_malformed_requests_are_rejected() {
    let (host, dispatcher) = controlled_host(None, None);
    let realm = expect_ok(host.start_realm());

    let outside = expect_err(block_on(realm.eval(
        "return freya.approval.request({ title = 'Approve' })",
        "@test/approval-outside-task",
        CallContext::new(),
    )));
    assert_eq!(outside.code(), LuaHostErrorCode::AsyncState);
    assert_eq!(dispatcher.pending(), 0);

    for (source, expected, label) in [
        (
            "return freya.approval.request('not a table')",
            LuaHostErrorCode::ValueInvalid,
            "non-table request",
        ),
        (
            "return freya.approval.request({ body = 'missing title' })",
            LuaHostErrorCode::ValueInvalid,
            "missing title",
        ),
        (
            "return freya.approval.request({ title = 42 })",
            LuaHostErrorCode::ValueInvalid,
            "non-string title",
        ),
        (
            "return freya.approval.request({ title = 'Approve', instance = 'other' })",
            LuaHostErrorCode::ValueInvalid,
            "forged identity field",
        ),
        (
            "return freya.approval.request({ title = 'Approve', payload = 0/0 })",
            LuaHostErrorCode::ValueInvalid,
            "non-finite payload",
        ),
        (
            "return freya.approval.request({ title = string.rep('x', 257) })",
            LuaHostErrorCode::InteractionRejected,
            "oversized title",
        ),
        (
            "return freya.approval.request({ title = 'Approve', body = string.rep('x', 4097) })",
            LuaHostErrorCode::InteractionRejected,
            "oversized body",
        ),
        (
            "return freya.approval.request({ title = '' })",
            LuaHostErrorCode::InteractionRejected,
            "empty title",
        ),
    ] {
        let error = expect_err(block_on(realm.eval(
            source,
            "@test/approval-invalid",
            CallContext::new(),
        )));
        assert_eq!(error.code(), expected, "{label}: {error}");
    }
    assert_eq!(dispatcher.pending(), 0);
    realm.shutdown();
}

#[test]
fn approval_request_payload_limits_are_enforced_by_the_realm_value_limits() {
    let limits = RealmLimits {
        value_limits: freya_lua_host::ValueLimits {
            max_string_bytes: 8,
            ..freya_lua_host::ValueLimits::default()
        },
        ..RealmLimits::default()
    };
    let (host, dispatcher) = controlled_host(Some(limits), None);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "return freya.approval.request({ title = 'Approve', payload = 'too many bytes' })",
        "@test/approval-payload-limit",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    assert_eq!(dispatcher.pending(), 0);
    realm.shutdown();
}

#[test]
fn approval_request_continuation_cancellation_resumes_with_structured_error() {
    let (host, dispatcher) = controlled_host(None, None);
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        spawn_requesting_task("return freya.approval.request({ title = 'Approve' })"),
        "@test/approval-cancel",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let recorded = dispatcher.take_request();
    assert!(recorded.continuation.fail(LuaHostError::new(
        LuaHostErrorCode::InteractionCancelled,
        "the owning run ended before the interaction was answered",
    )));

    let results = expect_ok(block_on(realm.eval(
        "return results",
        "@test/approval-cancel-results",
        CallContext::new(),
    )));
    assert_eq!(results.get("ok"), Some(&HostValue::Bool(false)));
    let message = match results.get("error").and_then(HostValue::as_str) {
        Some(message) => message,
        None => panic!("the structured failure message was lost: {results:?}"),
    };
    assert!(
        message.contains("[INTERACTION_CANCELLED]") && message.contains("the owning run ended"),
        "the structured error code was lost: {message}"
    );
    assert_eq!(
        results.get("after"),
        Some(&HostValue::String("resumed".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn a_dispatcher_without_interaction_support_reports_host_unavailable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        result = {}
        freya.async.spawn(function()
            local ok, err = pcall(function()
                return freya.approval.request({ title = "Approve" })
            end)
            result.ok = ok
            result.error = tostring(err)
        end)
        return true
        "#,
        "@test/approval-unsupported",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let result = expect_ok(block_on(realm.eval(
        "return result",
        "@test/approval-unsupported-result",
        CallContext::new(),
    )));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    let message = match result.get("error").and_then(HostValue::as_str) {
        Some(message) => message,
        None => panic!("the host-unavailable message was lost: {result:?}"),
    };
    assert!(
        message.contains("[HOST_UNAVAILABLE]"),
        "the structured host error was lost: {message}"
    );
    realm.shutdown();
}

#[test]
fn an_immediate_dispatcher_rejection_fails_the_task_without_suspending() {
    let dispatcher = Arc::new(RejectingDispatcher {
        error: LuaHostError::new(
            LuaHostErrorCode::InteractionRejected,
            "the pending interaction table is full",
        ),
    });
    let host = LuaHost::new(dispatcher);
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        result = {}
        freya.async.spawn(function()
            local ok, err = pcall(function()
                return freya.approval.request({ title = "Approve" })
            end)
            result.ok = ok
            result.error = tostring(err)
            result.done = true
        end)
        return true
        "#,
        "@test/approval-rejected",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let result = expect_ok(block_on(realm.eval(
        "return result",
        "@test/approval-rejected-result",
        CallContext::new(),
    )));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(result.get("done"), Some(&HostValue::Bool(true)));
    let message = match result.get("error").and_then(HostValue::as_str) {
        Some(message) => message,
        None => panic!("the rejection message was lost: {result:?}"),
    };
    assert!(
        message.contains("[INTERACTION_REJECTED]") && message.contains("table is full"),
        "the structured rejection code was lost: {message}"
    );
    realm.shutdown();
}

#[test]
fn cancelling_a_task_waiting_for_approval_settles_its_continuation_and_cancels_the_host_call() {
    let (host, dispatcher) = controlled_host(None, None);
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        outcomes = {}
        handle = freya.async.spawn(function()
            local ok, err = pcall(function()
                return freya.approval.request({ title = "Approve" })
            end)
            outcomes.ok = ok
            outcomes.error = tostring(err)
        end)
        return true
        "#,
        "@test/approval-task-cancel",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let recorded = dispatcher.take_request();
    assert!(!recorded.context.is_cancelled());
    assert!(!recorded.continuation.is_settled());

    let cancelled = expect_ok(block_on(realm.eval(
        "return handle:cancel()",
        "@test/approval-task-cancel-step",
        CallContext::new(),
    )));
    assert_eq!(cancelled, HostValue::Bool(true));
    assert!(
        recorded.context.is_cancelled(),
        "task cancellation must cancel the task's captured host CallContext token"
    );
    assert!(
        recorded.continuation.is_settled(),
        "task cancellation must settle the pending host continuation"
    );
    assert!(!recorded.continuation.complete(HostValue::Null));

    let state = expect_ok(block_on(realm.eval(
        "return { status = handle:status(), ok = outcomes.ok, error = outcomes.error }",
        "@test/approval-task-cancel-result",
        CallContext::new(),
    )));
    assert_eq!(
        state.get("status"),
        Some(&HostValue::String("cancelled".to_owned()))
    );
    assert_eq!(state.get("ok"), Some(&HostValue::Bool(false)));
    let error = state.get("error").and_then(HostValue::as_str).unwrap_or("");
    assert!(
        error.contains("CANCELLED"),
        "unexpected cancellation error: {error}"
    );
    realm.shutdown();
}
