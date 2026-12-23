//! Unit tests for the `interaction/v1` DTOs and pending interaction table.

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;

use freya_kernel::{Generation, KernelName, PluginId, Scope, ScopeId};
use freya_lua_host::{HostValue, ValueLimits};

use super::{
    ApprovalDecision, InteractionHandle, InteractionKind, InteractionPrompt,
    InteractionProtocolVersion, InteractionRequestId, InteractionResolution, InteractionToken,
    PendingInteraction,
};
use crate::capability::CapabilitySubject;
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::{AppInstanceId, RunId};
use crate::interaction::{InteractionCoordinator, DEFAULT_INTERACTION_CAPACITY};

const TEST_APP: &str = "lua.interaction.test";

type WaitFuture = Pin<Box<dyn Future<Output = Result<InteractionResolution, RuntimeError>>>>;

struct CountingWaker {
    count: AtomicUsize,
}

impl CountingWaker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            count: AtomicUsize::new(0),
        })
    }

    fn waker(self: &Arc<Self>) -> Waker {
        Waker::from(Arc::clone(self))
    }

    fn count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }
}

impl Wake for CountingWaker {
    fn wake(self: Arc<Self>) {
        let _previous = self.count.fetch_add(1, Ordering::Relaxed);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let _previous = self.count.fetch_add(1, Ordering::Relaxed);
    }
}

fn test_instance(sequence: u64) -> AppInstanceId {
    AppInstanceId::from_name(KernelName::from_string(format!(
        "freya.instance.interaction.{sequence}"
    )))
}

fn test_scope() -> ScopeId {
    Scope::new_root().id()
}

fn test_plugin(name: &str) -> PluginId {
    PluginId::from_string(name.to_owned())
}

fn test_run(sequence: u64) -> RunId {
    RunId::from_name(KernelName::from_string(format!(
        "freya.run.interaction.{sequence}"
    )))
}

fn test_subject(
    instance: &AppInstanceId,
    plugin: &PluginId,
    generation: Generation,
    scope_id: ScopeId,
) -> CapabilitySubject {
    CapabilitySubject::new(
        KernelName::from_string(TEST_APP.to_owned()),
        instance.clone(),
        plugin.clone(),
        generation,
        scope_id,
    )
}

fn test_coordinator(
    instance: &AppInstanceId,
    scope_id: ScopeId,
    capacity: usize,
) -> Arc<InteractionCoordinator> {
    Arc::new(InteractionCoordinator::new(
        instance.clone(),
        KernelName::from_string(TEST_APP.to_owned()),
        scope_id,
        capacity,
    ))
}

fn prompt(title: &str, payload: HostValue) -> InteractionPrompt {
    match InteractionPrompt::new(InteractionKind::Approval, title, payload) {
        Ok(prompt) => prompt,
        Err(error) => panic!("the test prompt must be valid: {error}"),
    }
}

fn open_request(
    coordinator: &Arc<InteractionCoordinator>,
    subject: CapabilitySubject,
    run_id: Option<RunId>,
    prompt: InteractionPrompt,
) -> InteractionHandle {
    match coordinator.open(subject, run_id, prompt, &ValueLimits::default()) {
        Ok(handle) => handle,
        Err(error) => panic!("the interaction request must be accepted: {error}"),
    }
}

fn open_request_result(
    coordinator: &Arc<InteractionCoordinator>,
    subject: CapabilitySubject,
    run_id: Option<RunId>,
    prompt: InteractionPrompt,
) -> Result<InteractionHandle, RuntimeError> {
    coordinator.open(subject, run_id, prompt, &ValueLimits::default())
}

fn pending_token(
    coordinator: &InteractionCoordinator,
    request_id: InteractionRequestId,
) -> InteractionToken {
    match coordinator
        .pending()
        .into_iter()
        .find(|view| view.request_id() == request_id)
    {
        Some(view) => view.token(),
        None => panic!("the pending interaction request was not listed"),
    }
}

fn parked_wait(handle: InteractionHandle, waker: &Waker, label: &str) -> WaitFuture {
    let mut future: WaitFuture = Box::pin(handle.wait());
    let mut context = Context::from_waker(waker);
    match future.as_mut().poll(&mut context) {
        Poll::Pending => future,
        Poll::Ready(result) => panic!("{label}: expected the waiter to park, got {result:?}"),
    }
}

fn finish_wait(
    mut future: WaitFuture,
    waker: &Waker,
    label: &str,
) -> Result<InteractionResolution, RuntimeError> {
    let mut context = Context::from_waker(waker);
    match future.as_mut().poll(&mut context) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("{label}: the waiter did not wake"),
    }
}

fn expect_code<T: fmt::Debug>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
    label: &str,
) -> RuntimeError {
    match result {
        Ok(value) => panic!("{label}: expected {code}, got {value:?}"),
        Err(error) => {
            assert_eq!(error.code(), code, "{label}: unexpected error code");
            assert!(!error.message().is_empty(), "{label}: empty message");
            error
        }
    }
}

fn expect_wait_code(
    result: Result<InteractionResolution, RuntimeError>,
    code: RuntimeErrorCode,
    label: &str,
) -> RuntimeError {
    match result {
        Ok(resolution) => panic!("{label}: expected {code}, got {resolution:?}"),
        Err(error) => {
            assert_eq!(error.code(), code, "{label}: unexpected error code");
            assert!(!error.message().is_empty(), "{label}: empty message");
            error
        }
    }
}

#[test]
fn interaction_protocol_uses_stable_interaction_v1_spelling() {
    assert_eq!(InteractionProtocolVersion::V1.as_str(), "interaction/v1");
    assert_eq!(
        InteractionProtocolVersion::CURRENT,
        InteractionProtocolVersion::V1
    );
    assert_eq!(
        InteractionProtocolVersion::CURRENT.to_string(),
        "interaction/v1"
    );
}

#[test]
fn interaction_kinds_and_approval_decisions_have_stable_spellings() {
    let kind = InteractionKind::Approval;
    assert_eq!(kind.as_str(), "approval");
    assert_eq!(kind.to_string(), "approval");

    let decisions = [
        (ApprovalDecision::Approve, "approve"),
        (ApprovalDecision::Deny, "deny"),
        (ApprovalDecision::Cancel, "cancel"),
    ];
    for (decision, spelling) in decisions {
        assert_eq!(decision.as_str(), spelling);
        assert_eq!(decision.to_string(), spelling);
    }
}

#[test]
fn interaction_prompt_validates_bounded_title_and_body() {
    let payload = HostValue::String("detail".to_owned());
    let title_at_bound = "t".repeat(InteractionPrompt::MAX_TITLE_BYTES);
    let valid = prompt(&title_at_bound, payload.clone());
    assert_eq!(valid.kind(), InteractionKind::Approval);
    assert_eq!(valid.title().len(), InteractionPrompt::MAX_TITLE_BYTES);
    assert_eq!(valid.body(), None);
    assert_eq!(valid.payload(), &payload);
    let valid = match valid.with_body("b".repeat(InteractionPrompt::MAX_BODY_BYTES)) {
        Ok(valid) => valid,
        Err(error) => panic!("a body at the bound must be accepted: {error}"),
    };
    assert_eq!(
        valid.body().map(str::len),
        Some(InteractionPrompt::MAX_BODY_BYTES)
    );
    let empty_body = match prompt("Review", HostValue::Null).with_body("") {
        Ok(valid) => valid,
        Err(error) => panic!("an empty body must be accepted: {error}"),
    };
    assert_eq!(empty_body.body(), Some(""));
    assert_eq!(empty_body.clone().into_payload(), HostValue::Null);

    for invalid_title in [
        String::new(),
        "t".repeat(InteractionPrompt::MAX_TITLE_BYTES + 1),
    ] {
        let error =
            match InteractionPrompt::new(InteractionKind::Approval, invalid_title, HostValue::Null)
            {
                Ok(prompt) => panic!("expected an invalid title, got {prompt:?}"),
                Err(error) => error,
            };
        assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    }
    let too_long_body = prompt("Review", HostValue::Null)
        .with_body("b".repeat(InteractionPrompt::MAX_BODY_BYTES + 1));
    match too_long_body {
        Ok(prompt) => panic!("expected an invalid body, got {prompt:?}"),
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument),
    }
    assert_eq!(DEFAULT_INTERACTION_CAPACITY, 32);
}

#[test]
fn interaction_request_ids_reject_zero_and_issued_tokens_are_unique_non_zero_and_opaque() {
    assert!(InteractionRequestId::new(0).is_none());
    let first_id = match InteractionRequestId::new(1) {
        Some(id) => id,
        None => panic!("identity one must be valid"),
    };
    assert_eq!(first_id.value(), 1);
    assert_eq!(first_id.to_string(), "interaction:1");

    let scope_id = test_scope();
    let instance = test_instance(1);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.app");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);
    let first = open_request(
        &coordinator,
        subject.clone(),
        None,
        prompt("Approve one", HostValue::Integer(1)),
    );
    let second = open_request(
        &coordinator,
        subject,
        None,
        prompt("Approve two", HostValue::Integer(2)),
    );
    assert_ne!(first.request_id(), second.request_id());

    let views = coordinator.pending();
    assert_eq!(views.len(), 2);
    let tokens: BTreeSet<InteractionToken> = views.iter().map(PendingInteraction::token).collect();
    assert_eq!(
        tokens.len(),
        views.len(),
        "every issued token must be unique"
    );
    let forged_zero = InteractionToken::from_raw(0);
    let forged_max = InteractionToken::from_raw(u64::MAX);
    for view in &views {
        assert_ne!(
            view.token(),
            forged_zero,
            "an issued interaction token must never be zero"
        );
        assert!(
            !tokens.contains(&forged_max),
            "an unrelated raw token must not match an issued token"
        );
        assert_eq!(view.protocol_version(), InteractionProtocolVersion::CURRENT);
        assert_eq!(view.kind(), InteractionKind::Approval);
        assert_eq!(view.instance_id(), &instance);
        assert_eq!(view.plugin_id(), &plugin);
        assert_eq!(view.generation(), generation);
        assert_eq!(view.scope_id(), scope_id);
        assert_eq!(view.request().subject().instance_id(), &instance);
    }
}

#[test]
fn a_registered_request_is_listed_then_resolved_once_to_the_requester() {
    let scope_id = test_scope();
    let instance = test_instance(2);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.approvals");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);
    let run = test_run(7);
    let payload = HostValue::map([
        (
            "tool".to_owned(),
            HostValue::String("write_file".to_owned()),
        ),
        ("count".to_owned(), HostValue::Integer(2)),
    ]);
    let request_prompt = match prompt("Run a tool?", payload.clone()).with_body("Writes one file") {
        Ok(prompt) => prompt,
        Err(error) => panic!("the test prompt body must be valid: {error}"),
    };
    let handle = open_request(
        &coordinator,
        subject.clone(),
        Some(run.clone()),
        request_prompt,
    );
    let request_id = handle.request_id();
    let views = coordinator.pending();
    assert_eq!(views.len(), 1);
    let view = &views[0];
    assert_eq!(view.protocol_version(), InteractionProtocolVersion::V1);
    assert_eq!(view.request_id(), request_id);
    assert_eq!(view.kind(), InteractionKind::Approval);
    assert_eq!(view.title(), "Run a tool?");
    assert_eq!(view.body(), Some("Writes one file"));
    assert_eq!(view.payload(), &payload);
    assert_eq!(view.instance_id(), &instance);
    assert_eq!(view.run_id(), Some(&run));
    assert_eq!(view.plugin_id(), &plugin);
    assert_eq!(view.generation(), generation);
    assert_eq!(view.scope_id(), scope_id);
    assert_eq!(view.request().subject(), &subject);
    assert_eq!(view.request().app_id().as_str(), TEST_APP);
    let token = view.token();

    let response_payload = HostValue::String("approved for one run".to_owned());
    let resolution = match coordinator.resolve_token(
        token,
        ApprovalDecision::Approve,
        response_payload.clone(),
        &ValueLimits::default(),
    ) {
        Ok(resolution) => resolution,
        Err(error) => panic!("the first resolve must win: {error}"),
    };
    assert_eq!(
        resolution.protocol_version(),
        InteractionProtocolVersion::V1
    );
    assert_eq!(resolution.request_id(), request_id);
    assert_eq!(resolution.decision(), ApprovalDecision::Approve);
    assert_eq!(resolution.payload(), &response_payload);
    assert!(coordinator.pending().is_empty());

    let waker = Waker::noop();
    let mut wait = Box::pin(handle.wait());
    let mut context = Context::from_waker(waker);
    match wait.as_mut().poll(&mut context) {
        Poll::Ready(Ok(resolved)) => {
            assert_eq!(resolved, resolution);
        }
        Poll::Ready(Err(error)) => panic!("the requester must receive the decision: {error}"),
        Poll::Pending => panic!("a resolution recorded before wait must be ready immediately"),
    }

    let replay = expect_code(
        coordinator.resolve_token(
            token,
            ApprovalDecision::Deny,
            HostValue::Null,
            &ValueLimits::default(),
        ),
        RuntimeErrorCode::InteractionRejected,
        "replaying a resolved token",
    );
    assert!(
        replay.message().contains("already resolved")
            || replay.message().contains("no longer pending"),
        "the replay rejection must explain the terminal state: {}",
        replay.message()
    );
    assert!(!coordinator.revoke_token(token, "late revoke"));
    assert!(coordinator.pending().is_empty());
}

#[test]
fn forged_unknown_and_foreign_tokens_are_rejected() {
    let scope_id = test_scope();
    let instance = test_instance(3);
    let other_instance = test_instance(4);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let other_coordinator = test_coordinator(&other_instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.tokens");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);
    let other_subject = test_subject(&other_instance, &plugin, generation, scope_id);

    for forged in [
        InteractionToken::from_raw(0),
        InteractionToken::from_raw(u64::MAX),
        InteractionToken::from_raw(123_456),
    ] {
        expect_code(
            coordinator.resolve_token(
                forged,
                ApprovalDecision::Approve,
                HostValue::Null,
                &ValueLimits::default(),
            ),
            RuntimeErrorCode::InteractionRejected,
            "forged token on an empty table",
        );
        assert!(!coordinator.revoke_token(forged, "forged revocation"));
    }

    let unknown_id = match InteractionRequestId::new(u64::MAX) {
        Some(id) => id,
        None => panic!("the maximum identity must be valid"),
    };
    assert!(!coordinator.revoke_request(&unknown_id, "unknown revocation"));

    let first = open_request(
        &coordinator,
        subject,
        None,
        prompt("Approve first", HostValue::Null),
    );
    let token = pending_token(&coordinator, first.request_id());
    let foreign = open_request(
        &other_coordinator,
        other_subject,
        None,
        prompt("Approve other", HostValue::Null),
    );
    let foreign_token = pending_token(&other_coordinator, foreign.request_id());
    assert_ne!(token, foreign_token);

    expect_code(
        coordinator.resolve_token(
            foreign_token,
            ApprovalDecision::Approve,
            HostValue::Null,
            &ValueLimits::default(),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token from another instance table",
    );
    assert_eq!(coordinator.pending().len(), 1);
    assert_eq!(other_coordinator.pending().len(), 1);

    expect_code(
        other_coordinator.resolve_token(
            token,
            ApprovalDecision::Approve,
            HostValue::Null,
            &ValueLimits::default(),
        ),
        RuntimeErrorCode::InteractionRejected,
        "cross-instance foreign token",
    );
    let resolved = match coordinator.resolve_token(
        token,
        ApprovalDecision::Deny,
        HostValue::Null,
        &ValueLimits::default(),
    ) {
        Ok(resolution) => resolution,
        Err(error) => panic!("the owning table must still resolve its token: {error}"),
    };
    assert_eq!(resolved.decision(), ApprovalDecision::Deny);
    assert!(coordinator.pending().is_empty());
    assert_eq!(other_coordinator.pending().len(), 1);
}

#[test]
fn payloads_outside_runtime_limits_are_rejected_without_consuming_requests() {
    let limits = ValueLimits::new(2, 2, 4);
    let scope_id = test_scope();
    let instance = test_instance(5);
    let coordinator = test_coordinator(&instance, scope_id, 2);
    let plugin = test_plugin("lua.interaction.limits");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);

    let oversized_request = prompt("Review", HostValue::String("12345".to_owned()));
    expect_code(
        coordinator.open(subject.clone(), None, oversized_request, &limits),
        RuntimeErrorCode::InteractionRejected,
        "oversized request payload",
    );
    assert!(coordinator.pending().is_empty());

    let mut deep = HostValue::Null;
    for _ in 0..3 {
        deep = HostValue::Array(vec![deep]);
    }
    let invalid_values = [
        HostValue::Float(f64::NAN),
        HostValue::Float(f64::INFINITY),
        HostValue::String("12345".to_owned()),
        HostValue::Array(vec![HostValue::Null; 3]),
        deep,
        HostValue::map([("12345".to_owned(), HostValue::Null)]),
    ];
    for value in invalid_values {
        let request_prompt = prompt("Review", value.clone());
        expect_code(
            coordinator.open(subject.clone(), None, request_prompt, &limits),
            RuntimeErrorCode::InteractionRejected,
            "an invalid request payload",
        );
    }
    assert!(coordinator.pending().is_empty());

    let valid = open_request(
        &coordinator,
        subject.clone(),
        None,
        prompt("Review", HostValue::Null),
    );
    let token = pending_token(&coordinator, valid.request_id());
    expect_code(
        coordinator.resolve_token(
            token,
            ApprovalDecision::Approve,
            HostValue::String("12345".to_owned()),
            &limits,
        ),
        RuntimeErrorCode::InteractionRejected,
        "oversized response payload",
    );
    assert_eq!(
        coordinator.pending().len(),
        1,
        "a rejected response payload must leave the request pending"
    );
    let resolved = match coordinator.resolve_token(
        token,
        ApprovalDecision::Approve,
        HostValue::Integer(1),
        &limits,
    ) {
        Ok(resolution) => resolution,
        Err(error) => panic!("a valid response after a rejected payload must resolve: {error}"),
    };
    assert_eq!(resolved.decision(), ApprovalDecision::Approve);
    assert_eq!(resolved.payload(), &HostValue::Integer(1));
    assert!(coordinator.pending().is_empty());
}

#[test]
fn a_full_pending_table_rejects_and_frees_capacity_on_resolution() {
    let scope_id = test_scope();
    let instance = test_instance(6);
    let coordinator = test_coordinator(&instance, scope_id, 2);
    let plugin = test_plugin("lua.interaction.capacity");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);

    let first = open_request(
        &coordinator,
        subject.clone(),
        None,
        prompt("First", HostValue::Null),
    );
    let second = open_request(
        &coordinator,
        subject.clone(),
        None,
        prompt("Second", HostValue::Null),
    );
    let error = expect_code(
        open_request_result(
            &coordinator,
            subject.clone(),
            None,
            prompt("Third", HostValue::Null),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a full pending interaction table",
    );
    assert!(
        error.message().contains("full"),
        "the capacity rejection must explain the bound: {}",
        error.message()
    );
    assert_eq!(coordinator.pending().len(), 2);

    let first_token = pending_token(&coordinator, first.request_id());
    let _resolved = match coordinator.resolve_token(
        first_token,
        ApprovalDecision::Approve,
        HostValue::Null,
        &ValueLimits::default(),
    ) {
        Ok(resolution) => resolution,
        Err(error) => panic!("resolving the first request must succeed: {error}"),
    };
    assert_eq!(coordinator.pending().len(), 1);
    let third = open_request(
        &coordinator,
        subject,
        None,
        prompt("Third", HostValue::Null),
    );
    assert_eq!(coordinator.pending().len(), 2);
    assert_ne!(third.request_id(), second.request_id());
    assert_ne!(third.request_id(), first.request_id());
}

#[test]
fn revoking_by_request_or_token_is_idempotent_and_wakes_the_requester() {
    let scope_id = test_scope();
    let instance = test_instance(7);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.revoke");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);

    let first = open_request(
        &coordinator,
        subject.clone(),
        None,
        prompt("First", HostValue::Null),
    );
    let first_id = first.request_id();
    let first_token = pending_token(&coordinator, first_id);
    let counter = CountingWaker::new();
    let waker = counter.waker();
    let first_wait = parked_wait(first, &waker, "first wait");

    assert!(coordinator.revoke_request(&first_id, "the interaction request was revoked"));
    assert!(!coordinator.revoke_request(&first_id, "the interaction request was revoked"));
    assert!(
        counter.count() > 0,
        "revoking a pending request must wake its requester"
    );
    let error = expect_wait_code(
        finish_wait(first_wait, &waker, "revoked by request"),
        RuntimeErrorCode::InteractionCancelled,
        "revoked by request",
    );
    assert!(error.message().contains("revoked"));
    expect_code(
        coordinator.resolve_token(
            first_token,
            ApprovalDecision::Approve,
            HostValue::Null,
            &ValueLimits::default(),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a revoked token must never resolve",
    );
    assert!(!coordinator.revoke_token(first_token, "late token revoke"));

    let second = open_request(
        &coordinator,
        subject,
        None,
        prompt("Second", HostValue::Null),
    );
    let second_id = second.request_id();
    let second_token = pending_token(&coordinator, second_id);
    let counter = CountingWaker::new();
    let waker = counter.waker();
    let second_wait = parked_wait(second, &waker, "second wait");
    assert!(coordinator.revoke_token(second_token, "the interaction request was revoked"));
    assert!(!coordinator.revoke_token(second_token, "the interaction request was revoked"));
    assert!(counter.count() > 0);
    let _error = expect_wait_code(
        finish_wait(second_wait, &waker, "revoked by token"),
        RuntimeErrorCode::InteractionCancelled,
        "revoked by token",
    );
    assert!(coordinator.pending().is_empty());
    assert!(!coordinator.revoke_request(&second_id, "late request revoke"));
}

#[test]
fn revoking_a_run_only_removes_requests_bound_to_that_run() {
    let scope_id = test_scope();
    let instance = test_instance(8);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.runs");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);
    let run = test_run(11);
    let other_run = test_run(12);

    let run_request = open_request(
        &coordinator,
        subject.clone(),
        Some(run.clone()),
        prompt("Run approval", HostValue::Null),
    );
    let other_run_request = open_request(
        &coordinator,
        subject.clone(),
        Some(other_run.clone()),
        prompt("Other run approval", HostValue::Null),
    );
    let instance_request = open_request(
        &coordinator,
        subject,
        None,
        prompt("Instance approval", HostValue::Null),
    );
    let run_token = pending_token(&coordinator, run_request.request_id());
    let counter = CountingWaker::new();
    let waker = counter.waker();
    let run_wait = parked_wait(run_request, &waker, "run-bound wait");

    assert_eq!(coordinator.revoke_run(&run, "the owning run ended"), 1);
    assert_eq!(coordinator.revoke_run(&run, "the owning run ended"), 0);
    assert!(counter.count() > 0);
    let error = expect_wait_code(
        finish_wait(run_wait, &waker, "run revocation"),
        RuntimeErrorCode::InteractionCancelled,
        "run revocation",
    );
    assert!(error.message().contains("run"));
    expect_code(
        coordinator.resolve_token(
            run_token,
            ApprovalDecision::Approve,
            HostValue::Null,
            &ValueLimits::default(),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a run-revoked token",
    );

    let remaining = coordinator.pending();
    assert_eq!(remaining.len(), 2);
    assert!(remaining
        .iter()
        .any(|view| view.request_id() == other_run_request.request_id()));
    assert!(remaining
        .iter()
        .any(|view| view.request_id() == instance_request.request_id()));
    let instance_token = pending_token(&coordinator, instance_request.request_id());
    let _resolved = match coordinator.resolve_token(
        instance_token,
        ApprovalDecision::Approve,
        HostValue::Null,
        &ValueLimits::default(),
    ) {
        Ok(resolution) => resolution,
        Err(error) => panic!("an unbound request must survive a run revocation: {error}"),
    };
    assert_eq!(coordinator.pending().len(), 1);
}

#[test]
fn revoking_one_plugin_generation_rejects_stale_reopens_and_keeps_new_generations() {
    let scope_id = test_scope();
    let instance = test_instance(9);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.reload");
    let old_generation = Generation::allocate();
    let new_generation = Generation::allocate();
    assert!(new_generation > old_generation);
    let old_subject = test_subject(&instance, &plugin, old_generation, scope_id);
    let new_subject = test_subject(&instance, &plugin, new_generation, scope_id);

    let old_request = open_request(
        &coordinator,
        old_subject.clone(),
        None,
        prompt("Old activation approval", HostValue::Null),
    );
    let old_token = pending_token(&coordinator, old_request.request_id());
    let counter = CountingWaker::new();
    let waker = counter.waker();
    let old_wait = parked_wait(old_request, &waker, "old generation wait");

    assert_eq!(
        coordinator.revoke_plugin_generation(
            &plugin,
            old_generation,
            "the plugin activation ended before the interaction was answered"
        ),
        1
    );
    assert_eq!(
        coordinator.revoke_plugin_generation(
            &plugin,
            old_generation,
            "the plugin activation ended before the interaction was answered"
        ),
        0
    );
    assert!(counter.count() > 0);
    let error = expect_wait_code(
        finish_wait(old_wait, &waker, "plugin generation revocation"),
        RuntimeErrorCode::InteractionCancelled,
        "plugin generation revocation",
    );
    assert!(error.message().contains("plugin"));
    expect_code(
        coordinator.resolve_token(
            old_token,
            ApprovalDecision::Approve,
            HostValue::Null,
            &ValueLimits::default(),
        ),
        RuntimeErrorCode::InteractionRejected,
        "an old generation token",
    );
    assert!(coordinator.pending().is_empty());

    let stale_reopen = expect_code(
        open_request_result(
            &coordinator,
            old_subject,
            None,
            prompt("Late old activation approval", HostValue::Null),
        ),
        RuntimeErrorCode::InteractionRejected,
        "reopening a revoked activation generation",
    );
    assert!(
        stale_reopen.message().contains("revoked"),
        "the stale generation rejection must explain revocation: {}",
        stale_reopen.message()
    );

    let new_request = open_request(
        &coordinator,
        new_subject,
        None,
        prompt("New activation approval", HostValue::Null),
    );
    assert_eq!(coordinator.pending().len(), 1);
    assert_eq!(coordinator.pending()[0].generation(), new_generation);
    let new_token = pending_token(&coordinator, new_request.request_id());
    let resolved = match coordinator.resolve_token(
        new_token,
        ApprovalDecision::Approve,
        HostValue::Null,
        &ValueLimits::default(),
    ) {
        Ok(resolution) => resolution,
        Err(error) => panic!("a fresh generation must be able to request approval: {error}"),
    };
    assert_eq!(resolved.decision(), ApprovalDecision::Approve);
}

#[test]
fn closing_the_table_revokes_every_pending_request_and_rejects_late_opens() {
    let scope_id = test_scope();
    let instance = test_instance(10);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.close");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);

    let first = open_request(
        &coordinator,
        subject.clone(),
        None,
        prompt("First", HostValue::Null),
    );
    let second = open_request(
        &coordinator,
        subject.clone(),
        None,
        prompt("Second", HostValue::Null),
    );
    let first_token = pending_token(&coordinator, first.request_id());
    let counter = CountingWaker::new();
    let waker = counter.waker();
    let first_wait = parked_wait(first, &waker, "first close wait");
    let second_wait = parked_wait(second, &waker, "second close wait");

    assert_eq!(
        coordinator.close("the app instance stopped or was aborted"),
        2
    );
    assert_eq!(
        coordinator.close("the app instance stopped or was aborted"),
        0
    );
    assert!(counter.count() > 0);
    let _first_error = expect_wait_code(
        finish_wait(first_wait, &waker, "close first"),
        RuntimeErrorCode::InteractionCancelled,
        "close first",
    );
    let _second_error = expect_wait_code(
        finish_wait(second_wait, &waker, "close second"),
        RuntimeErrorCode::InteractionCancelled,
        "close second",
    );
    expect_code(
        coordinator.resolve_token(
            first_token,
            ApprovalDecision::Approve,
            HostValue::Null,
            &ValueLimits::default(),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token after instance close",
    );
    assert!(coordinator.pending().is_empty());
    let error = expect_code(
        open_request_result(&coordinator, subject, None, prompt("Late", HostValue::Null)),
        RuntimeErrorCode::InteractionRejected,
        "opening after close",
    );
    assert!(
        error.message().contains("stopped"),
        "a late open must explain the stopped instance: {}",
        error.message()
    );
}

#[test]
fn dropping_the_requester_handle_revokes_the_pending_request() {
    let scope_id = test_scope();
    let instance = test_instance(11);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.drop");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);

    let handle = open_request(
        &coordinator,
        subject,
        None,
        prompt("Abandoned", HostValue::Null),
    );
    let token = pending_token(&coordinator, handle.request_id());
    assert_eq!(coordinator.pending().len(), 1);
    drop(handle);
    assert!(coordinator.pending().is_empty());
    expect_code(
        coordinator.resolve_token(
            token,
            ApprovalDecision::Approve,
            HostValue::Null,
            &ValueLimits::default(),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token after the requester dropped its handle",
    );
    assert!(!coordinator.revoke_token(token, "late revoke"));
}

#[test]
fn a_mismatched_subject_binding_is_rejected_without_consuming_capacity() {
    let scope_id = test_scope();
    let instance = test_instance(12);
    let coordinator = test_coordinator(&instance, scope_id, 1);
    let plugin = test_plugin("lua.interaction.binding");
    let generation = Generation::allocate();
    let other_instance = test_instance(13);

    let foreign_instance = test_subject(&other_instance, &plugin, generation, scope_id);
    expect_code(
        open_request_result(
            &coordinator,
            foreign_instance,
            None,
            prompt("Foreign", HostValue::Null),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a subject for another instance",
    );
    let foreign_scope = test_subject(&instance, &plugin, generation, test_scope());
    expect_code(
        open_request_result(
            &coordinator,
            foreign_scope,
            None,
            prompt("Foreign scope", HostValue::Null),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a subject for another scope",
    );
    let foreign_app = CapabilitySubject::new(
        KernelName::from_string("lua.interaction.other".to_owned()),
        instance.clone(),
        plugin.clone(),
        generation,
        scope_id,
    );
    expect_code(
        open_request_result(
            &coordinator,
            foreign_app,
            None,
            prompt("Foreign app", HostValue::Null),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a subject for another app",
    );
    assert!(coordinator.pending().is_empty());
    let valid_subject = test_subject(&instance, &plugin, generation, scope_id);
    let _handle = open_request(
        &coordinator,
        valid_subject,
        None,
        prompt("Fits capacity", HostValue::Null),
    );
    assert_eq!(coordinator.pending().len(), 1);
}

#[test]
fn concurrent_resolutions_for_one_token_have_exactly_one_winner() {
    let scope_id = test_scope();
    let instance = test_instance(14);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.concurrent");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);
    let handle = open_request(&coordinator, subject, None, prompt("Race", HostValue::Null));
    let request_id = handle.request_id();
    let token = pending_token(&coordinator, request_id);

    let worker_count = 4;
    let barrier = Arc::new(Barrier::new(worker_count));
    let mut joins = Vec::with_capacity(worker_count);
    for index in 0..worker_count {
        let coordinator = Arc::clone(&coordinator);
        let barrier = Arc::clone(&barrier);
        joins.push(thread::spawn(move || {
            barrier.wait();
            let decision = if index % 2 == 0 {
                ApprovalDecision::Approve
            } else {
                ApprovalDecision::Deny
            };
            let payload = HostValue::Integer(i64::from(index as u32));
            match coordinator.resolve_token(token, decision, payload, &ValueLimits::default()) {
                Ok(resolution) => Ok(resolution),
                Err(error) => Err(error.code()),
            }
        }));
    }

    let mut winners = Vec::new();
    let mut rejections = 0;
    for join in joins {
        match join.join() {
            Ok(Ok(resolution)) => winners.push(resolution),
            Ok(Err(code)) => {
                assert_eq!(code, RuntimeErrorCode::InteractionRejected);
                rejections += 1;
            }
            Err(_) => panic!("a resolve worker panicked"),
        }
    }
    assert_eq!(winners.len(), 1, "exactly one concurrent resolve must win");
    assert_eq!(rejections, worker_count - 1);
    assert_eq!(winners[0].request_id(), request_id);
    assert!(coordinator.pending().is_empty());

    let waker = Waker::noop();
    let mut wait = Box::pin(handle.wait());
    let mut context = Context::from_waker(waker);
    match wait.as_mut().poll(&mut context) {
        Poll::Ready(Ok(resolution)) => assert_eq!(resolution, winners[0]),
        Poll::Ready(Err(error)) => {
            panic!("the waiter must receive the winning resolution: {error}")
        }
        Poll::Pending => panic!("the waiter must be ready after a resolution"),
    }
}

#[test]
fn dropping_a_pending_wait_future_revokes_the_request() {
    let scope_id = test_scope();
    let instance = test_instance(15);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.wait-drop");
    let generation = Generation::allocate();
    let subject = test_subject(&instance, &plugin, generation, scope_id);
    let handle = open_request(
        &coordinator,
        subject,
        None,
        prompt("Abandoned wait", HostValue::Null),
    );
    let token = pending_token(&coordinator, handle.request_id());
    let waker = Waker::noop();
    let future = parked_wait(handle, waker, "abandoned wait");
    assert_eq!(coordinator.pending().len(), 1);
    drop(future);
    assert!(coordinator.pending().is_empty());
    expect_code(
        coordinator.resolve_token(
            token,
            ApprovalDecision::Approve,
            HostValue::Null,
            &ValueLimits::default(),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token after its wait future was dropped",
    );
}

#[test]
fn revoking_a_staged_newer_generation_keeps_the_older_generation_serving() {
    let scope_id = test_scope();
    let instance = test_instance(12);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.staged-reload");
    let serving_generation = Generation::allocate();
    let staged_generation = Generation::allocate();
    assert!(staged_generation > serving_generation);
    let serving_subject = test_subject(&instance, &plugin, serving_generation, scope_id);
    let staged_subject = test_subject(&instance, &plugin, staged_generation, scope_id);

    let serving_request = open_request(
        &coordinator,
        serving_subject.clone(),
        None,
        prompt("Serving activation approval", HostValue::Null),
    );
    let serving_token = pending_token(&coordinator, serving_request.request_id());

    // A failed staged activation rolls back its own generation only.
    assert_eq!(
        coordinator.revoke_plugin_generation(
            &plugin,
            staged_generation,
            "the staged activation rollback ended before the interaction was answered",
        ),
        0
    );
    assert_eq!(coordinator.pending().len(), 1);
    assert_eq!(coordinator.pending()[0].generation(), serving_generation);
    assert!(coordinator.contains_request(&serving_request.request_id()));

    let resolved = match coordinator.resolve_token(
        serving_token,
        ApprovalDecision::Approve,
        HostValue::Null,
        &ValueLimits::default(),
    ) {
        Ok(resolution) => resolution,
        Err(error) => panic!("the serving generation token must stay resolvable: {error}"),
    };
    assert_eq!(resolved.decision(), ApprovalDecision::Approve);
    let mut waiter: WaitFuture = Box::pin(serving_request.wait());
    let mut wait_context = Context::from_waker(Waker::noop());
    match waiter.as_mut().poll(&mut wait_context) {
        Poll::Ready(Ok(waited)) => assert_eq!(waited.decision(), ApprovalDecision::Approve),
        Poll::Ready(Err(error)) => panic!("the serving generation waiter failed: {error}"),
        Poll::Pending => panic!("a resolved serving generation wait must not park"),
    }
    let reopened = open_request(
        &coordinator,
        serving_subject,
        None,
        prompt("Serving activation reopened", HostValue::Null),
    );
    assert_eq!(coordinator.pending().len(), 1);
    assert_eq!(coordinator.pending()[0].request_id(), reopened.request_id());
    let _revoked = coordinator.revoke_request(&reopened.request_id(), "cleanup");

    expect_code(
        open_request_result(
            &coordinator,
            staged_subject,
            None,
            prompt("Staged activation approval", HostValue::Null),
        ),
        RuntimeErrorCode::InteractionRejected,
        "the rolled-back staged generation stays rejected",
    );
}

#[test]
fn stale_generation_after_newer_live_generation_remains_rejected_by_watermark() {
    let scope_id = test_scope();
    let instance = test_instance(13);
    let coordinator = test_coordinator(&instance, scope_id, 4);
    let plugin = test_plugin("lua.interaction.watermark");
    let old_generation = Generation::allocate();
    let new_generation = Generation::allocate();
    let old_subject = test_subject(&instance, &plugin, old_generation, scope_id);
    let new_subject = test_subject(&instance, &plugin, new_generation, scope_id);
    let old_handle = open_request(
        &coordinator,
        old_subject.clone(),
        None,
        prompt("Old generation request", HostValue::Null),
    );
    drop(old_handle);
    let _revoked =
        coordinator.revoke_plugin_generation(&plugin, old_generation, "activation reloaded");
    expect_code(
        open_request_result(
            &coordinator,
            old_subject.clone(),
            None,
            prompt("Late old generation request", HostValue::Null),
        ),
        RuntimeErrorCode::InteractionRejected,
        "the exact revoked generation is rejected",
    );
    let new_handle = open_request(
        &coordinator,
        new_subject,
        None,
        prompt("New generation request", HostValue::Null),
    );
    drop(new_handle);
    expect_code(
        open_request_result(
            &coordinator,
            old_subject,
            None,
            prompt("Stale old generation request", HostValue::Null),
        ),
        RuntimeErrorCode::InteractionRejected,
        "a generation older than the observed live generation is rejected after prune",
    );
}
