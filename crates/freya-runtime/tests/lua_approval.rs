//! End-to-end Lua approval flow over the runtime interaction coordinator.
//!
//! These tests drive the public `RuntimeHandle` API against a real Lua app
//! whose tracked `freya.async` tasks call `freya.approval.request`. They assert
//! the rules the approval flow exists to preserve: the waiting task suspends
//! without blocking the realm, the runtime binds the request to the live app
//! instance and plugin generation, resolution resumes Lua once with the
//! decision and payload, and invalid, foreign, duplicate, revoked and
//! lifecycle-ended requests never resume Lua with a forged decision.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use freya_capabilities::ScriptedGenerator;
use freya_runtime::{
    AppInstanceId, ApprovalDecision, HostValue, InteractionResponse, LuaPackage, PackageSource,
    Runtime, RuntimeErrorCode, UiNode,
};
use purr_kit::inference::Provider;

use common::block_on;

const APP_ID: &str = "lua.approval.app";

const APP_SOURCE: &str = r#"
local results = {}
local last_status = "idle"

local function render()
    return "A=" .. tostring(results.A) .. ";B=" .. tostring(results.B) .. ";last=" .. last_status
end

freya.ui.view("approval.main", { slot = "main", title = "Approval" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "status", text = render() }
        }
    }
end)

local function run_request(tag, input)
    local ok, reply = pcall(function()
        return freya.approval.request({
            title = input.title,
            body = input.body,
            payload = { tag = tag }
        })
    end)
    if ok then
        results[tag] = reply.decision .. ":" .. tostring(reply.payload.note) .. ":" .. reply.request_id
    else
        results[tag] = "error:" .. tostring(reply)
    end
    freya.ui.invalidate("approval.main")
end

freya.context.register_service("approval.start", function(input)
    local tag = input.tag
    last_status = "started:" .. tag
    freya.async.spawn(function()
        run_request(tag, input)
    end)
    return { started = tag }
end)

freya.app.command("ready", function()
    return { ready = true, status = last_status }
end)

freya.app.command("ask_run", function(input)
    local tag = input.tag
    last_status = "run-started:" .. tag
    freya.async.spawn(function()
        run_request(tag, input)
    end)
    return { started = tag }
end)

freya.app.command("bad_request", function()
    last_status = "bad"
    freya.async.spawn(function()
        local ok, err = pcall(function()
            return freya.approval.request({ title = string.rep("x", 257) })
        end)
        last_status = tostring(ok) .. ":" .. tostring(err)
        freya.ui.invalidate("approval.main")
    end)
    return { started = true }
end)

local tracked_task = nil
freya.context.register_service("approval.tracked", function(input)
    if input.op == "spawn" then
        tracked_task = freya.async.spawn(function()
            run_request(input.tag, input)
        end)
        return { ok = true, started = input.tag }
    elseif input.op == "cancel" then
        if tracked_task == nil then
            return { ok = true, cancelled = false, status = "nil" }
        end
        return { ok = true, cancelled = tracked_task:cancel() }
    elseif input.op == "status" then
        if tracked_task == nil then
            return { ok = true, status = "nil" }
        end
        return { ok = true, status = tracked_task:status() }
    end
    return { ok = false }
end)
"#;

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{label}: {error}"),
    }
}

fn expect_err<T>(
    result: Result<T, freya_runtime::RuntimeError>,
    label: &str,
) -> freya_runtime::RuntimeError {
    match result {
        Ok(_) => panic!("{label}: expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn plain_runtime() -> Runtime {
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator,
        Err(error) => panic!("the scripted generator could not be built: {error}"),
    };
    Runtime::new(Provider::new(Arc::new(generator)))
}

fn start_app(runtime: &Runtime, id: &str) -> AppInstanceId {
    let app = LuaPackage::new(id, "1.0.0")
        .provide("approval.start")
        .provide("approval.tracked")
        .with_source(PackageSource::inline(APP_SOURCE, format!("@{id}/init.lua")));
    common::expect_ok(block_on(runtime.start_app(app, Vec::new())))
}

fn service_input(tag: &str, title: &str, body: &str) -> HostValue {
    HostValue::map([
        ("tag".to_owned(), HostValue::String(tag.to_owned())),
        ("title".to_owned(), HostValue::String(title.to_owned())),
        ("body".to_owned(), HostValue::String(body.to_owned())),
    ])
}

fn start_request(runtime: &Runtime, instance: &AppInstanceId, tag: &str, title: &str, body: &str) {
    let started = expect_ok(
        block_on(runtime.call_service(instance, "approval.start", service_input(tag, title, body))),
        "approval.start service",
    );
    assert_eq!(
        started.get("started"),
        Some(&HostValue::String(tag.to_owned()))
    );
}

fn snapshot_has_text(node: &UiNode, expected: &str) -> bool {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => children
            .iter()
            .any(|child| snapshot_has_text(child, expected)),
        UiNode::Text { text, .. } => text.contains(expected),
        UiNode::Button { label, .. } => label.contains(expected),
        UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::TextInput { .. }
        | UiNode::Select { .. }
        | UiNode::Checkbox { .. }
        | UiNode::Image { .. } => false,
    }
}

fn snapshot_contains(runtime: &Runtime, instance: &AppInstanceId, expected: &str) -> bool {
    match runtime.ui_snapshot(instance) {
        Ok(snapshot) => snapshot
            .views()
            .iter()
            .any(|view| snapshot_has_text(view.tree().root(), expected)),
        Err(_) => false,
    }
}

fn wait_for_snapshot_text(
    runtime: &Runtime,
    instance: &AppInstanceId,
    expected: &str,
    label: &str,
) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = expect_ok(runtime.ui_snapshot(instance), label);
        if snapshot
            .views()
            .iter()
            .any(|view| snapshot_has_text(view.tree().root(), expected))
        {
            return snapshot.revision();
        }
        if Instant::now() >= deadline {
            panic!("{label}: the UI snapshot never contained `{expected}`");
        }
        let seen_revision = snapshot.revision();
        let _changed = expect_ok(
            block_on(runtime.wait_ui_snapshot(instance, seen_revision)),
            label,
        );
    }
}

#[test]
fn lua_approval_request_suspends_and_resumes_once_with_decision_payload_and_realm_usable() {
    let runtime = plain_runtime();
    let instance = start_app(&runtime, APP_ID);
    start_request(
        &runtime,
        &instance,
        "A",
        "Run search",
        "Allow a web search?",
    );

    let snapshot = expect_ok(
        runtime.pending_interaction_snapshot(&instance),
        "pending snapshot while waiting",
    );
    assert_eq!(snapshot.instance_id(), &instance);
    assert_eq!(snapshot.len(), 1);
    let pending = match snapshot.interactions().first() {
        Some(pending) => pending,
        None => panic!("the Lua approval request must be pending"),
    };
    assert_eq!(pending.title(), "Run search");
    assert_eq!(pending.body(), Some("Allow a web search?"));
    assert_eq!(pending.run_id(), None);
    assert_eq!(
        pending.payload().get("tag"),
        Some(&HostValue::String("A".to_owned()))
    );
    let app = match runtime.app_runtime(&instance) {
        Some(app) => app,
        None => panic!("the app instance must expose its active Lua runtime"),
    };
    assert_eq!(pending.plugin_id(), app.plugin_id());
    let seen_revision = snapshot.revision();
    let token = pending.token();

    // The realm owner thread stays schedulable while the approval waits: a
    // normal app command still runs and observes the pre-decision state.
    let ready = expect_ok(
        block_on(runtime.run(&instance, "ready", HostValue::Null)),
        "ready command while approval waits",
    );
    assert_eq!(
        ready.value().get("status"),
        Some(&HostValue::String("started:A".to_owned()))
    );
    assert!(snapshot_contains(&runtime, &instance, "A=nil"));

    // A malformed response payload is rejected and leaves the request pending.
    let invalid_payload = expect_err(
        runtime.resolve_interaction(
            &instance,
            InteractionResponse::new(token, ApprovalDecision::Approve, HostValue::Float(f64::NAN)),
        ),
        "non-finite response payload",
    );
    assert_eq!(
        invalid_payload.code(),
        RuntimeErrorCode::InteractionRejected
    );
    assert_eq!(
        expect_ok(
            runtime.pending_interaction_snapshot(&instance),
            "pending snapshot after rejected payload"
        )
        .len(),
        1
    );

    expect_ok(
        runtime.resolve_interaction(
            &instance,
            InteractionResponse::new(
                token,
                ApprovalDecision::Approve,
                HostValue::map([("note".to_owned(), HostValue::String("allowed".to_owned()))]),
            ),
        ),
        "resolve approval",
    );
    let resolved = expect_ok(
        block_on(runtime.wait_pending_interaction_snapshot(&instance, seen_revision)),
        "wait for pending snapshot revision",
    );
    assert!(resolved.is_empty());
    assert!(resolved.revision() > seen_revision);

    let _revision = wait_for_snapshot_text(
        &runtime,
        &instance,
        "A=approve:allowed:interaction:",
        "Lua approval resume",
    );

    // A duplicate resolution of the same token is rejected and never resumes
    // Lua a second time.
    let duplicate = expect_err(
        runtime.resolve_interaction(
            &instance,
            InteractionResponse::new(
                token,
                ApprovalDecision::Deny,
                HostValue::map([("note".to_owned(), HostValue::String("late".to_owned()))]),
            ),
        ),
        "duplicate resolution",
    );
    assert_eq!(duplicate.code(), RuntimeErrorCode::InteractionRejected);
    assert!(snapshot_contains(
        &runtime,
        &instance,
        "A=approve:allowed:interaction:"
    ));
    assert!(!snapshot_contains(&runtime, &instance, "A=deny"));

    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn concurrent_lua_approval_requests_and_foreign_tokens_are_isolated() {
    let runtime = plain_runtime();
    let first_instance = start_app(&runtime, "lua.approval.first");
    let second_instance = start_app(&runtime, "lua.approval.second");

    start_request(&runtime, &first_instance, "A", "Approve A", "first");
    start_request(&runtime, &first_instance, "B", "Approve B", "second");

    let snapshot = expect_ok(
        runtime.pending_interaction_snapshot(&first_instance),
        "two pending requests",
    );
    assert_eq!(snapshot.len(), 2);
    let requests: Vec<_> = snapshot.interactions().to_vec();
    let first = &requests[0];
    let second = &requests[1];
    assert_eq!(first.title(), "Approve A");
    assert_eq!(second.title(), "Approve B");
    assert_ne!(first.token(), second.token());

    // A token from the first instance is rejected through the second instance
    // before any Lua waiter observes a decision.
    let foreign = expect_err(
        runtime.resolve_interaction(
            &second_instance,
            InteractionResponse::new(first.token(), ApprovalDecision::Deny, HostValue::Null),
        ),
        "foreign instance resolution",
    );
    assert_eq!(foreign.code(), RuntimeErrorCode::InteractionRejected);
    assert_eq!(
        expect_ok(
            runtime.pending_interaction_snapshot(&first_instance),
            "pending after foreign resolution"
        )
        .len(),
        2
    );

    // Resolve the second request first and verify only its task resumes.
    expect_ok(
        runtime.resolve_interaction(
            &first_instance,
            InteractionResponse::new(
                second.token(),
                ApprovalDecision::Deny,
                HostValue::map([("note".to_owned(), HostValue::String("denied".to_owned()))]),
            ),
        ),
        "resolve second request",
    );
    wait_for_snapshot_text(
        &runtime,
        &first_instance,
        ";B=deny:denied:interaction:",
        "second task resume",
    );
    assert!(snapshot_contains(&runtime, &first_instance, "A=nil"));
    assert_eq!(
        expect_ok(
            runtime.pending_interaction_snapshot(&first_instance),
            "one pending after resolving second"
        )
        .len(),
        1
    );

    expect_ok(
        runtime.resolve_interaction(
            &first_instance,
            InteractionResponse::new(
                first.token(),
                ApprovalDecision::Cancel,
                HostValue::map([("note".to_owned(), HostValue::String("cancelled".to_owned()))]),
            ),
        ),
        "resolve first request",
    );
    wait_for_snapshot_text(
        &runtime,
        &first_instance,
        "A=cancel:cancelled:interaction:",
        "first task resume",
    );
    assert!(expect_ok(
        runtime.pending_interaction_snapshot(&first_instance),
        "no pending after both resolved"
    )
    .is_empty());
    expect_ok(block_on(runtime.stop_app(&first_instance)), "stop first");
    expect_ok(block_on(runtime.stop_app(&second_instance)), "stop second");
}

#[test]
fn revoked_and_run_bound_lua_requests_resume_with_structured_cancellation() {
    let runtime = plain_runtime();
    let instance = start_app(&runtime, "lua.approval.revoke");

    start_request(&runtime, &instance, "A", "Revoke me", "revoked");
    let token = match expect_ok(
        runtime.pending_interaction_snapshot(&instance),
        "pending before revoke",
    )
    .interactions()
    .first()
    {
        Some(pending) => pending.token(),
        None => panic!("the request must be pending before revocation"),
    };
    assert!(runtime.revoke_interaction_token(token));
    assert!(!runtime.revoke_interaction_token(token));
    assert!(expect_ok(
        runtime.pending_interaction_snapshot(&instance),
        "pending after revoke"
    )
    .is_empty());
    let late = expect_err(
        runtime.resolve_interaction(
            &instance,
            InteractionResponse::new(token, ApprovalDecision::Approve, HostValue::Null),
        ),
        "late resolution after revoke",
    );
    assert_eq!(late.code(), RuntimeErrorCode::InteractionRejected);

    wait_for_snapshot_text(&runtime, &instance, "A=error:", "revoked task resume");
    assert!(snapshot_contains(
        &runtime,
        &instance,
        "INTERACTION_CANCELLED"
    ));

    // A run-bound request is revoked when the run finishes; the waiting task
    // resumes with the structured cancellation instead of a forged decision.
    let run_input = service_input("B", "Run approval", "run bound");
    let _outcome = expect_ok(
        block_on(runtime.run(&instance, "ask_run", run_input)),
        "run ask_run",
    );
    wait_for_snapshot_text(&runtime, &instance, "B=error:", "run-bound task resume");
    assert!(snapshot_contains(
        &runtime,
        &instance,
        "INTERACTION_CANCELLED"
    ));
    assert!(expect_ok(
        runtime.pending_interaction_snapshot(&instance),
        "no pending after run completion"
    )
    .is_empty());

    // Malformed or oversized Lua requests fail before registering a request.
    let _bad = expect_ok(
        block_on(runtime.run(&instance, "bad_request", HostValue::Null)),
        "bad_request run",
    );
    wait_for_snapshot_text(
        &runtime,
        &instance,
        "last=false:",
        "malformed Lua approval request",
    );
    assert!(expect_ok(
        runtime.pending_interaction_snapshot(&instance),
        "no pending after malformed request"
    )
    .is_empty());
    expect_ok(block_on(runtime.stop_app(&instance)), "stop_app");
}

#[test]
fn stopping_an_app_with_a_pending_lua_approval_closes_the_realm_and_clears_the_request() {
    let runtime = plain_runtime();
    let instance = start_app(&runtime, "lua.approval.stop");
    start_request(&runtime, &instance, "A", "Stop me", "stop");
    assert_eq!(
        expect_ok(
            runtime.pending_interaction_snapshot(&instance),
            "pending before stop"
        )
        .len(),
        1
    );
    let report = expect_ok(
        block_on(runtime.stop_app(&instance)),
        "stop_app while approval pending",
    );
    assert!(report.scope_closed());
    let error = expect_err(
        runtime.pending_interaction_snapshot(&instance),
        "pending snapshot after stop",
    );
    assert_eq!(error.code(), RuntimeErrorCode::InstanceNotFound);
}

#[test]
fn cancelling_a_tracked_task_awaiting_approval_revokes_the_request_and_frees_capacity() {
    let generator = expect_ok(
        ScriptedGenerator::with_text("scripted/model", "answer"),
        "scripted generator",
    );
    let runtime = expect_ok(
        Runtime::with_interaction_capacity(Provider::new(Arc::new(generator)), 1),
        "Runtime::with_interaction_capacity",
    );
    let instance = start_app(&runtime, "lua.approval.task-cancel");

    let started = expect_ok(
        block_on(runtime.call_service(
            &instance,
            "approval.tracked",
            HostValue::map([
                ("op".to_owned(), HostValue::String("spawn".to_owned())),
                ("tag".to_owned(), HostValue::String("A".to_owned())),
                (
                    "title".to_owned(),
                    HostValue::String("Cancel me".to_owned()),
                ),
                ("body".to_owned(), HostValue::String("cancel".to_owned())),
            ]),
        )),
        "spawn tracked approval task",
    );
    assert_eq!(started.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        started.get("started"),
        Some(&HostValue::String("A".to_owned()))
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let token = loop {
        let snapshot = expect_ok(
            runtime.pending_interaction_snapshot(&instance),
            "pending snapshot before task cancel",
        );
        if let Some(pending) = snapshot.interactions().first() {
            break pending.token();
        }
        assert!(
            Instant::now() < deadline,
            "the approval request never became pending"
        );
        std::thread::sleep(Duration::from_millis(5));
    };

    let cancelled = expect_ok(
        block_on(runtime.call_service(
            &instance,
            "approval.tracked",
            HostValue::map([
                ("op".to_owned(), HostValue::String("cancel".to_owned())),
                ("tag".to_owned(), HostValue::String("A".to_owned())),
            ]),
        )),
        "cancel tracked approval task",
    );
    assert_eq!(cancelled.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(cancelled.get("cancelled"), Some(&HostValue::Bool(true)));

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if expect_ok(
            runtime.pending_interaction_snapshot(&instance),
            "pending snapshot after task cancel",
        )
        .is_empty()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cancelling the task left the pending interaction alive"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let rejected = expect_err(
        runtime.resolve_interaction(
            &instance,
            InteractionResponse::new(token, ApprovalDecision::Approve, HostValue::Null),
        ),
        "token after task cancel",
    );
    assert_eq!(rejected.code(), RuntimeErrorCode::InteractionRejected);

    let status = expect_ok(
        block_on(runtime.call_service(
            &instance,
            "approval.tracked",
            HostValue::map([
                ("op".to_owned(), HostValue::String("status".to_owned())),
                ("tag".to_owned(), HostValue::String("A".to_owned())),
            ]),
        )),
        "tracked task status",
    );
    assert_eq!(status.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        status.get("status"),
        Some(&HostValue::String("cancelled".to_owned())),
        "{status:?}"
    );
    // Capacity one is freed once the cancelled task's pending interaction is
    // dropped, so a fresh approval request can become pending.
    let second = expect_ok(
        block_on(runtime.call_service(
            &instance,
            "approval.tracked",
            HostValue::map([
                ("op".to_owned(), HostValue::String("spawn".to_owned())),
                ("tag".to_owned(), HostValue::String("B".to_owned())),
                ("title".to_owned(), HostValue::String("Second".to_owned())),
                ("body".to_owned(), HostValue::String("second".to_owned())),
            ]),
        )),
        "spawn second approval task",
    );
    assert_eq!(second.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        second.get("started"),
        Some(&HostValue::String("B".to_owned()))
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if !expect_ok(
            runtime.pending_interaction_snapshot(&instance),
            "pending snapshot for second request",
        )
        .is_empty()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "approval capacity was not freed after task cancellation"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}
