//! Contract tests for the `interaction/v1` pending request primitive.
//!
//! These tests drive the public runtime handle against real Lua app instances.
//! They assert the rule the primitive exists to preserve: a request is bound
//! to the live instance, plugin generation and optional run, listed as a
//! read-only view with an opaque token, resolved exactly once, and revoked
//! with a structured cancellation when the run, plugin activation or app
//! instance lifecycle ends.

mod common;

use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    AppInstanceId, ApprovalDecision, CallContext, Cancellation, HostValue, InteractionHandle,
    InteractionKind, InteractionPrompt, InteractionProtocolVersion, InteractionRequestId,
    InteractionResolution, InteractionResponse, InteractionToken, LuaPackage, PackageSource,
    PendingInteraction, RunHandle, RunId, Runtime, RuntimeError, RuntimeErrorCode,
};
use purr_kit::inference::Provider;

use common::block_on;

const APP_ID: &str = "lua.interaction.app";

const APP_SOURCE: &str = r#"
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
"#;

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> T {
    common::expect_ok(result.map_err(|error| format!("{label}: {error}")))
}

fn expect_err<T>(result: Result<T, RuntimeError>, label: &str) -> RuntimeError {
    match result {
        Ok(_) => panic!("{label}: expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn expect_code<T>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
    label: &str,
) -> RuntimeError {
    let error = expect_err(result, label);
    assert_eq!(error.code(), code, "{label}: unexpected error code");
    assert!(!error.message().is_empty(), "{label}: empty message");
    error
}

fn plain_runtime(capacity: Option<usize>) -> Runtime {
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator,
        Err(error) => panic!("the scripted generator could not be built: {error}"),
    };
    let provider = Provider::new(Arc::new(generator));
    match capacity {
        Some(capacity) => expect_ok(
            Runtime::with_interaction_capacity(provider, capacity),
            "Runtime::with_interaction_capacity",
        ),
        None => Runtime::new(provider),
    }
}

fn gated_runtime() -> (Runtime, ScriptedGate, Receiver<()>) {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator
            .with_gate(gate.clone())
            .with_entry_signal(entered_tx),
        Err(error) => panic!("the scripted generator could not be built: {error}"),
    };
    let runtime = Runtime::new(Provider::new(Arc::new(generator)));
    (runtime, gate, entered_rx)
}

fn start_app(runtime: &Runtime) -> AppInstanceId {
    let app = LuaPackage::new(APP_ID, "1.0.0").with_source(PackageSource::inline(
        APP_SOURCE,
        "@lua.interaction.app/init.lua",
    ));
    expect_ok(block_on(runtime.start_app(app, Vec::new())), "start_app")
}

fn app_context(runtime: &Runtime, instance: &AppInstanceId) -> CallContext {
    let app = match runtime.app_runtime(instance) {
        Some(app) => app,
        None => panic!("the app instance has no active Lua runtime"),
    };
    CallContext::new()
        .with_app(APP_ID)
        .with_instance(instance.as_str())
        .with_plugin(app.plugin_id().as_str())
        .with_activation_generation(app.generation().to_string())
}

fn run_context(runtime: &Runtime, instance: &AppInstanceId, run: &RunId) -> CallContext {
    app_context(runtime, instance).with_run(run.as_str())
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

fn prompt(title: &str, payload: HostValue) -> InteractionPrompt {
    expect_ok(
        InteractionPrompt::new(InteractionKind::Approval, title, payload),
        "InteractionPrompt::new",
    )
}

fn open_request(
    runtime: &Runtime,
    context: &CallContext,
    title: &str,
    payload: HostValue,
) -> InteractionHandle {
    expect_ok(
        runtime.request_interaction(context, prompt(title, payload)),
        "request_interaction",
    )
}

fn pending_views(runtime: &Runtime, instance: &AppInstanceId) -> Vec<PendingInteraction> {
    expect_ok(
        runtime.pending_interactions(instance),
        "pending_interactions",
    )
}

fn pending_for(
    runtime: &Runtime,
    instance: &AppInstanceId,
    request_id: InteractionRequestId,
) -> PendingInteraction {
    match pending_views(runtime, instance)
        .into_iter()
        .find(|view| view.request_id() == request_id)
    {
        Some(view) => view,
        None => panic!("the pending interaction request was not listed"),
    }
}

fn wait(handle: InteractionHandle) -> Result<InteractionResolution, RuntimeError> {
    block_on(handle.wait())
}

fn resolve(
    runtime: &Runtime,
    instance: &AppInstanceId,
    token: InteractionToken,
    decision: ApprovalDecision,
    payload: HostValue,
) -> Result<InteractionResolution, RuntimeError> {
    runtime.resolve_interaction(instance, InteractionResponse::new(token, decision, payload))
}

#[test]
fn a_pending_interaction_is_listed_resolved_once_and_wakes_the_requester() {
    let runtime = plain_runtime(None);
    let instance = start_app(&runtime);
    let context = app_context(&runtime, &instance);
    let generation = match runtime.app_runtime(&instance) {
        Some(app) => app.generation(),
        None => panic!("the app instance has no active Lua runtime"),
    };
    let app_payload = HostValue::map([
        (
            "tool".to_owned(),
            HostValue::String("write_file".to_owned()),
        ),
        ("path".to_owned(), HostValue::String("notes.md".to_owned())),
    ]);
    let request_prompt = expect_ok(
        prompt("Run a tool?", app_payload.clone()).with_body("Writes one file"),
        "prompt body",
    );
    let handle = expect_ok(
        runtime.request_interaction(&context, request_prompt),
        "request_interaction",
    );
    let request_id = handle.request_id();

    let views = pending_views(&runtime, &instance);
    assert_eq!(views.len(), 1);
    let view = &views[0];
    assert_eq!(view.protocol_version(), InteractionProtocolVersion::V1);
    assert_eq!(view.request_id(), request_id);
    assert_eq!(view.kind(), InteractionKind::Approval);
    assert_eq!(view.title(), "Run a tool?");
    assert_eq!(view.body(), Some("Writes one file"));
    assert_eq!(view.payload(), &app_payload);
    assert_eq!(view.instance_id(), &instance);
    assert_eq!(view.run_id(), None);
    assert_eq!(view.plugin_id().as_str(), APP_ID);
    assert_eq!(view.generation(), generation);
    assert_eq!(view.scope_id(), view.request().scope_id());
    assert_eq!(view.request().instance_id(), &instance);
    assert_eq!(view.request().plugin_id().as_str(), APP_ID);
    let token = view.token();

    let response_payload = HostValue::String("approved".to_owned());
    let resolution = expect_ok(
        resolve(
            &runtime,
            &instance,
            token,
            ApprovalDecision::Approve,
            response_payload.clone(),
        ),
        "resolve_interaction",
    );
    assert_eq!(
        resolution.protocol_version(),
        InteractionProtocolVersion::V1
    );
    assert_eq!(resolution.request_id(), request_id);
    assert_eq!(resolution.decision(), ApprovalDecision::Approve);
    assert_eq!(resolution.payload(), &response_payload);
    assert!(pending_views(&runtime, &instance).is_empty());

    let waited = expect_ok(wait(handle), "wait for the resolved interaction");
    assert_eq!(waited, resolution);

    let replay = expect_code(
        resolve(
            &runtime,
            &instance,
            token,
            ApprovalDecision::Deny,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "replaying a resolved token",
    );
    assert!(
        replay.message().contains("already resolved")
            || replay.message().contains("no longer pending"),
        "the replay must explain its terminal state: {}",
        replay.message()
    );
    assert!(!runtime.revoke_interaction_token(token));
    let unknown_id = match InteractionRequestId::new(u64::MAX) {
        Some(id) => id,
        None => panic!("the maximum request identity must be valid"),
    };
    assert!(!runtime.revoke_interaction(&unknown_id));
}

#[test]
fn foreign_tokens_and_stopped_instances_are_rejected_without_consuming_requests() {
    let runtime = plain_runtime(None);
    let first_instance = start_app(&runtime);
    let second_instance = start_app(&runtime);
    let first_context = app_context(&runtime, &first_instance);
    let second_context = app_context(&runtime, &second_instance);

    let first_handle = open_request(&runtime, &first_context, "First instance", HostValue::Null);
    let first_token = pending_for(&runtime, &first_instance, first_handle.request_id()).token();
    let second_handle = open_request(
        &runtime,
        &second_context,
        "Second instance",
        HostValue::Null,
    );
    let second_token = pending_for(&runtime, &second_instance, second_handle.request_id()).token();

    expect_code(
        resolve(
            &runtime,
            &second_instance,
            first_token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "a foreign instance token",
    );
    expect_code(
        resolve(
            &runtime,
            &first_instance,
            second_token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token resolved through another expected instance",
    );
    assert_eq!(pending_views(&runtime, &first_instance).len(), 1);
    assert_eq!(pending_views(&runtime, &second_instance).len(), 1);

    let resolution = expect_ok(
        resolve(
            &runtime,
            &first_instance,
            first_token,
            ApprovalDecision::Deny,
            HostValue::Null,
        ),
        "resolve in the owning instance",
    );
    assert_eq!(resolution.decision(), ApprovalDecision::Deny);
    assert_eq!(
        expect_ok(wait(first_handle), "first requester waits").decision(),
        ApprovalDecision::Deny
    );

    let report = expect_ok(
        block_on(runtime.stop_app(&second_instance)),
        "stop second app",
    );
    assert!(report.scope_closed());
    expect_code(
        resolve(
            &runtime,
            &second_instance,
            second_token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token for a stopped instance",
    );
    assert_eq!(
        expect_err(wait(second_handle), "second requester cancellation").code(),
        RuntimeErrorCode::InteractionCancelled
    );
    expect_code(
        runtime.pending_interactions(&second_instance),
        RuntimeErrorCode::InstanceNotFound,
        "pending list after stop",
    );
}

#[test]
fn invalid_caller_bindings_and_full_capacity_are_rejected() {
    let runtime = plain_runtime(Some(1));
    let instance = start_app(&runtime);
    let context = app_context(&runtime, &instance);
    let plugin = match context.plugin_id() {
        Some(plugin) => plugin.to_owned(),
        None => panic!("the app context must carry its plugin identity"),
    };

    let incomplete = [
        (CallContext::new(), "missing all identities"),
        (
            CallContext::new().with_instance(instance.as_str()),
            "missing app and plugin",
        ),
        (
            CallContext::new()
                .with_app(APP_ID)
                .with_instance(instance.as_str()),
            "missing plugin",
        ),
        (
            CallContext::new()
                .with_app(APP_ID)
                .with_plugin(plugin.clone()),
            "missing instance",
        ),
        (
            CallContext::new()
                .with_app("lua.interaction.other")
                .with_instance(instance.as_str())
                .with_plugin(plugin.clone()),
            "wrong app package",
        ),
        (
            CallContext::new()
                .with_app(APP_ID)
                .with_instance("freya.instance.foreign")
                .with_plugin(plugin.clone()),
            "foreign instance",
        ),
        (
            CallContext::new()
                .with_app(APP_ID)
                .with_instance(instance.as_str())
                .with_plugin("lua.interaction.missing"),
            "unmounted plugin",
        ),
    ];
    for (invalid_context, label) in incomplete {
        expect_code(
            runtime.request_interaction(&invalid_context, prompt(label, HostValue::Null)),
            RuntimeErrorCode::InteractionRejected,
            label,
        );
    }

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled = context.clone().with_cancellation(cancellation);
    expect_code(
        runtime.request_interaction(&cancelled, prompt("cancelled context", HostValue::Null)),
        RuntimeErrorCode::InteractionRejected,
        "cancelled caller context",
    );
    let unknown_run = context.clone().with_run("freya.run.missing");
    expect_code(
        runtime.request_interaction(&unknown_run, prompt("missing run", HostValue::Null)),
        RuntimeErrorCode::InteractionRejected,
        "a run binding that is not active",
    );
    assert!(pending_views(&runtime, &instance).is_empty());

    let first = open_request(&runtime, &context, "First", HostValue::Null);
    let error = expect_code(
        runtime.request_interaction(&context, prompt("Second", HostValue::Null)),
        RuntimeErrorCode::InteractionRejected,
        "a full pending interaction table",
    );
    assert!(
        error.message().contains("full"),
        "the capacity rejection must explain the bound: {}",
        error.message()
    );
    let first_token = pending_for(&runtime, &instance, first.request_id()).token();
    let _resolved = expect_ok(
        resolve(
            &runtime,
            &instance,
            first_token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        "resolve the first request",
    );
    let second = open_request(&runtime, &context, "Second", HostValue::Null);
    assert_eq!(pending_views(&runtime, &instance).len(), 1);
    assert_ne!(second.request_id(), first.request_id());
    drop(second);
    assert!(pending_views(&runtime, &instance).is_empty());
}

#[test]
fn revoking_by_request_or_token_is_idempotent_and_rejects_later_answers() {
    let runtime = plain_runtime(None);
    let instance = start_app(&runtime);
    let context = app_context(&runtime, &instance);
    let first = open_request(&runtime, &context, "Revoke by request", HostValue::Null);
    let first_id = first.request_id();
    let first_token = pending_for(&runtime, &instance, first_id).token();
    assert!(runtime.revoke_interaction(&first_id));
    assert!(!runtime.revoke_interaction(&first_id));
    let error = expect_err(wait(first), "revoked request waiter");
    assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled);
    assert!(error.message().contains("revoked"));
    expect_code(
        resolve(
            &runtime,
            &instance,
            first_token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "a request-revoked token",
    );
    assert!(!runtime.revoke_interaction_token(first_token));

    let second = open_request(&runtime, &context, "Revoke by token", HostValue::Null);
    let second_id = second.request_id();
    let second_token = pending_for(&runtime, &instance, second_id).token();
    assert!(runtime.revoke_interaction_token(second_token));
    assert!(!runtime.revoke_interaction_token(second_token));
    assert!(!runtime.revoke_interaction(&second_id));
    let error = expect_err(wait(second), "token-revoked request waiter");
    assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled);
    expect_code(
        resolve(
            &runtime,
            &instance,
            second_token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token-revoked token",
    );
    assert!(pending_views(&runtime, &instance).is_empty());
}

#[test]
fn cancelling_a_run_revokes_only_its_run_bound_interactions() {
    let (runtime, _gate, entered) = gated_runtime();
    let instance = start_app(&runtime);
    let run_handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = run_handle.id().clone();
    let run_bound_context = run_context(&runtime, &instance, &run_id);
    let instance_context = app_context(&runtime, &instance);

    let run_bound = open_request(
        &runtime,
        &run_bound_context,
        "Run approval",
        HostValue::Null,
    );
    let run_bound_token = pending_for(&runtime, &instance, run_bound.request_id()).token();
    let instance_bound = open_request(
        &runtime,
        &instance_context,
        "Instance approval",
        HostValue::Null,
    );
    let instance_token = pending_for(&runtime, &instance, instance_bound.request_id()).token();
    assert_eq!(
        pending_for(&runtime, &instance, run_bound.request_id())
            .run_id()
            .map(|run| run.as_str()),
        Some(run_id.as_str())
    );

    assert!(runtime.cancel_run(&run_id));
    assert!(
        runtime.cancel_run(&run_id),
        "a cancelling run stays active until its handle finishes"
    );
    assert_eq!(pending_views(&runtime, &instance).len(), 1);
    assert_eq!(
        pending_for(&runtime, &instance, instance_bound.request_id()).request_id(),
        instance_bound.request_id()
    );
    let error = expect_err(wait(run_bound), "run-bound waiter");
    assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled);
    expect_code(
        resolve(
            &runtime,
            &instance,
            run_bound_token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "a run-cancelled token",
    );
    let resolved = expect_ok(
        resolve(
            &runtime,
            &instance,
            instance_token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        "the instance-bound request survives run cancellation",
    );
    assert_eq!(resolved.decision(), ApprovalDecision::Approve);
    assert_eq!(
        expect_ok(wait(instance_bound), "instance-bound waiter").decision(),
        ApprovalDecision::Approve
    );
}

#[test]
fn run_completion_revokes_pending_run_bound_interactions() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime);
    let run_handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = run_handle.id().clone();
    let context = run_context(&runtime, &instance, &run_id);
    let handle = open_request(
        &runtime,
        &context,
        "Approve before completion",
        HostValue::Null,
    );
    let token = pending_for(&runtime, &instance, handle.request_id()).token();

    gate.open();
    let outcome = expect_ok(block_on(run_handle.wait()), "waiting for the run");
    assert_eq!(outcome.run(), &run_id);
    assert!(!runtime.is_run_active(&run_id));
    assert!(pending_views(&runtime, &instance).is_empty());
    let error = expect_err(wait(handle), "run completion waiter");
    assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled);
    assert!(
        error.message().contains("run"),
        "the cancellation must name the owning run: {}",
        error.message()
    );
    expect_code(
        resolve(
            &runtime,
            &instance,
            token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token after run completion",
    );
}

#[test]
fn dropping_a_run_handle_revokes_pending_run_bound_interactions() {
    let (runtime, _gate, entered) = gated_runtime();
    let instance = start_app(&runtime);
    let run_handle = start_gated_run(&runtime, &instance, &entered);
    let run_id = run_handle.id().clone();
    let context = run_context(&runtime, &instance, &run_id);
    let handle = open_request(&runtime, &context, "Approve before drop", HostValue::Null);
    let token = pending_for(&runtime, &instance, handle.request_id()).token();

    drop(run_handle);
    assert!(!runtime.is_run_active(&run_id));
    assert!(pending_views(&runtime, &instance).is_empty());
    let error = expect_err(wait(handle), "dropped run wait");
    assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled);
    expect_code(
        resolve(
            &runtime,
            &instance,
            token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token from a dropped run handle",
    );
}

#[test]
fn stopping_an_app_revokes_pending_interactions_and_rejects_later_answers() {
    let runtime = plain_runtime(None);
    let instance = start_app(&runtime);
    let context = app_context(&runtime, &instance);
    let handle = open_request(&runtime, &context, "Stop approval", HostValue::Null);
    let token = pending_for(&runtime, &instance, handle.request_id()).token();

    let report = expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
    assert!(report.scope_closed());
    let error = expect_err(wait(handle), "stopped app waiter");
    assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled);
    expect_code(
        resolve(
            &runtime,
            &instance,
            token,
            ApprovalDecision::Approve,
            HostValue::Null,
        ),
        RuntimeErrorCode::InteractionRejected,
        "a token after stop_app",
    );
    expect_code(
        runtime.pending_interactions(&instance),
        RuntimeErrorCode::InstanceNotFound,
        "pending list after stop_app",
    );
    assert!(!runtime.revoke_interaction_token(token));
}

#[test]
fn a_zero_interaction_capacity_is_rejected() {
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator,
        Err(error) => panic!("the scripted generator could not be built: {error}"),
    };
    let provider = Provider::new(Arc::new(generator));
    let error = expect_err(
        Runtime::with_interaction_capacity(provider, 0),
        "zero interaction capacity",
    );
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    assert!(error.message().contains("greater than zero"));
}
