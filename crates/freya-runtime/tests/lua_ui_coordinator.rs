//! End-to-end wiring of the runtime UI coordinator to Lua views and actions.
//!
//! These tests drive the public `RuntimeHandle` APIs only: committed Lua views
//! render through their realm owner thread into owned snapshots, action tokens
//! authorize against the exact published revision, invalidations re-render and
//! failed renders keep the last committed tree.

mod common;

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use freya_capabilities::ScriptedGenerator;
use freya_runtime::{
    AppInstanceId, HostValue, LuaPackage, PackageSource, Runtime, RuntimeErrorCode,
    UiActionRequest, UiActionToken, UiNode, UiSlot, UiSnapshot, UiTree, ValueLimits,
};
use purr_kit::inference::Provider;

use common::{block_on, expect_ok};

const ACTION_APP: &str = r#"
local count = 0
freya.ui.view("chat.main", { slot = "main", title = "Chat" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "count", text = "count " .. count },
            { type = "button", key = "send", label = "Send", action = "send" }
        }
    }
end)
freya.ui.action("chat.main", "send", function(arguments)
    count = count + 1
    return { count = count, text = arguments.text }
end)
"#;

const INVALIDATE_APP: &str = r#"
local value = 0
freya.context.register_service("lua.ui.service", function()
    value = value + 10
    freya.ui.invalidate("ui.main")
    return { value = value }
end)
freya.app.command("poke", function()
    value = value + 1
    freya.ui.invalidate("ui.main")
    freya.ui.invalidate("ui.main")
    freya.ui.invalidate("ui.main")
    return { value = value }
end)
freya.ui.view("ui.main", { slot = "main" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "value", text = "value " .. value },
            { type = "button", key = "bump", label = "Bump", action = "bump" }
        }
    }
end)
freya.ui.action("ui.main", "bump", function()
    value = value + 100
    freya.ui.invalidate("ui.main")
    return { value = value }
end)
"#;

const MULTI_APP: &str = r#"
local app_count = 0
freya.ui.view("alpha.main", { slot = "main", title = "Alpha" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "app", text = "app " .. app_count },
            { type = "button", key = "inc_app", label = "Inc", action = "inc_app" }
        }
    }
end)
freya.ui.action("alpha.main", "inc_app", function()
    app_count = app_count + 1
    return { count = app_count }
end)
freya.ui.view("zeta.status", { slot = "status" }, function()
    return { type = "text", key = "status", text = "status" }
end)
"#;

const MULTI_PANEL_SOURCE: &str = r#"
local panel_count = 0
freya.ui.view("mid.panel", { slot = "panel", title = "Panel" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "panel", text = "panel " .. panel_count },
            { type = "button", key = "inc_panel", label = "Inc", action = "inc_panel" }
        }
    }
end)
freya.ui.action("mid.panel", "inc_panel", function()
    panel_count = panel_count + 1
    return { count = panel_count }
end)
"#;

const FAILING_VIEW_APP: &str = r#"
local mode = "good"
freya.ui.view("chat.main", { slot = "main" }, function()
    if mode == "error" then
        error("view exploded")
    end
    if mode == "invalid" then
        return { type = "canvas", key = "root" }
    end
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "mode", text = "mode " .. mode },
            { type = "button", key = "switch", label = "Switch", action = "switch" }
        }
    }
end)
freya.ui.action("chat.main", "switch", function(arguments)
    mode = arguments.mode
    return { mode = mode }
end)
"#;

fn expect_err<T, E>(result: Result<T, E>) -> E {
    match result {
        Ok(_) => panic!("expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn test_runtime() -> Runtime {
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "hi"));
    Runtime::new(Provider::new(Arc::new(generator)))
}

fn package(name: &str, source: &str) -> LuaPackage {
    LuaPackage::new(name, "1.0.0")
        .with_source(PackageSource::inline(source, format!("@{name}/init.lua")))
}

fn collect_texts(node: &UiNode, texts: &mut Vec<String>) {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                collect_texts(child, texts);
            }
        }
        UiNode::Text { text, .. } => texts.push(text.clone()),
        UiNode::Button { label, .. } => texts.push(format!("button:{label}")),
        UiNode::TextInput { label, .. } => texts.push(format!("input:{label}")),
        UiNode::Select { label, .. } => texts.push(format!("select:{label}")),
        UiNode::Checkbox { label, .. } => texts.push(format!("checkbox:{label}")),
        UiNode::Image { .. } => {}
        UiNode::Spacer { .. } | UiNode::Divider { .. } => {}
    }
}

fn view_texts(tree: &UiTree) -> Vec<String> {
    let mut texts = Vec::new();
    collect_texts(tree.root(), &mut texts);
    texts
}

fn first_action(tree: &UiTree) -> UiActionToken {
    fn walk(node: &UiNode) -> Option<UiActionToken> {
        match node {
            UiNode::Column { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Panel { children, .. }
            | UiNode::Scroll { children, .. } => children.iter().find_map(walk),
            UiNode::Button { action, .. }
            | UiNode::TextInput { action, .. }
            | UiNode::Select { action, .. }
            | UiNode::Checkbox { action, .. } => Some(*action),
            UiNode::Spacer { .. }
            | UiNode::Divider { .. }
            | UiNode::Text { .. }
            | UiNode::Image { .. } => None,
        }
    }
    walk(tree.root()).unwrap_or_else(|| panic!("the view tree has no action node"))
}

fn dispatch(
    runtime: &Runtime,
    token: UiActionToken,
    values: HostValue,
) -> Result<(), freya_runtime::RuntimeError> {
    block_on(runtime.dispatch_ui_action(UiActionRequest::new(token, values)))
}

fn text_argument(text: &str) -> HostValue {
    HostValue::map([("text".to_owned(), HostValue::String(text.to_owned()))])
}

fn mode_argument(mode: &str) -> HostValue {
    HostValue::map([("mode".to_owned(), HostValue::String(mode.to_owned()))])
}

fn snapshot(runtime: &Runtime, instance: &AppInstanceId) -> UiSnapshot {
    expect_ok(runtime.ui_snapshot(instance))
}

fn snapshot_summary(snapshot: &UiSnapshot) -> Vec<(String, UiSlot, Option<String>, Vec<String>)> {
    snapshot
        .views()
        .iter()
        .map(|view| {
            (
                view.contribution_id().as_str().to_owned(),
                view.slot(),
                view.title().map(str::to_owned),
                view_texts(view.tree()),
            )
        })
        .collect()
}

#[test]
fn a_lua_view_renders_actions_and_republishes_with_fresh_tokens() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.action.app", ACTION_APP), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 1);
    assert_eq!(initial.views().len(), 1);
    assert_eq!(initial.views()[0].contribution_id().as_str(), "chat.main");
    assert_eq!(initial.views()[0].slot(), UiSlot::Main);
    assert_eq!(initial.views()[0].title(), Some("Chat"));
    assert_eq!(
        view_texts(initial.views()[0].tree()),
        vec!["count 0".to_owned(), "button:Send".to_owned()]
    );
    let token = first_action(initial.views()[0].tree());

    let request = UiActionRequest::new(token, text_argument("hello"));
    let (dispatched, waited) = block_on(async {
        tokio::join!(
            runtime.dispatch_ui_action(request),
            runtime.wait_ui_snapshot(&instance, initial.revision())
        )
    });
    expect_ok(dispatched);
    let rendered = expect_ok(waited);
    assert_eq!(rendered.revision(), 2);
    assert_eq!(
        view_texts(rendered.views()[0].tree()),
        vec!["count 1".to_owned(), "button:Send".to_owned()]
    );
    let fresh = first_action(rendered.views()[0].tree());
    assert_ne!(fresh, token);

    let stale = expect_err(dispatch(&runtime, token, text_argument("again")));
    assert_eq!(stale.code(), RuntimeErrorCode::UiActionRejected);

    expect_ok(dispatch(&runtime, fresh, text_argument("second")));
    let latest = snapshot(&runtime, &instance);
    assert_eq!(latest.revision(), 3);
    assert_eq!(
        view_texts(latest.views()[0].tree()),
        vec!["count 2".to_owned(), "button:Send".to_owned()]
    );
    assert_eq!(
        rendered.revision(),
        2,
        "an earlier snapshot stays unchanged after later commits"
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn dispatch_ui_action_rejects_invalid_payloads_before_running_the_lua_callback() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.payload.app", ACTION_APP), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    let token = first_action(initial.views()[0].tree());
    let limits = ValueLimits::default();

    let mut deep = HostValue::Null;
    for _ in 0..=limits.max_depth {
        deep = HostValue::Array(vec![deep]);
    }
    let oversized_string = HostValue::map([(
        "text".to_owned(),
        HostValue::String("x".repeat(limits.max_string_bytes + 1)),
    )]);
    let too_many_items = HostValue::map([(
        "text".to_owned(),
        HostValue::Array(vec![HostValue::Null; limits.max_items + 1]),
    )]);
    let non_finite = HostValue::map([("text".to_owned(), HostValue::Float(f64::NAN))]);

    for payload in [deep, oversized_string, too_many_items, non_finite] {
        let error = expect_err(dispatch(&runtime, token, payload));
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert!(
            error.message().contains("payload"),
            "the payload rejection reason was lost: {}",
            error.message()
        );
    }
    let unchanged = snapshot(&runtime, &instance);
    assert_eq!(unchanged.revision(), initial.revision());
    assert_eq!(
        view_texts(unchanged.views()[0].tree())[0],
        "count 0",
        "invalid payloads must never run the Lua action callback"
    );

    expect_ok(dispatch(&runtime, token, text_argument("hello")));
    let rendered = snapshot(&runtime, &instance);
    assert_eq!(rendered.revision(), initial.revision() + 1);
    assert_eq!(
        view_texts(rendered.views()[0].tree())[0],
        "count 1",
        "a valid payload still reaches the action callback"
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn invalidate_from_command_action_and_service_coalesces_into_one_republish() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(runtime.start_app(
        package("lua.ui.invalidate.app", INVALIDATE_APP).provide("lua.ui.service"),
        Vec::new(),
    )));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 1);
    assert_eq!(
        view_texts(initial.views()[0].tree()),
        vec!["value 0".to_owned(), "button:Bump".to_owned()]
    );

    expect_ok(block_on(runtime.run(&instance, "poke", HostValue::Null)));
    let after_command = expect_ok(block_on(
        runtime.wait_ui_snapshot(&instance, initial.revision()),
    ));
    assert_eq!(
        after_command.revision(),
        2,
        "three invalidations in one command callback coalesce to one render"
    );
    assert_eq!(
        view_texts(after_command.views()[0].tree()),
        vec!["value 1".to_owned(), "button:Bump".to_owned()]
    );

    let token = first_action(after_command.views()[0].tree());
    expect_ok(dispatch(&runtime, token, HostValue::Null));
    let after_action = snapshot(&runtime, &instance);
    assert_eq!(
        after_action.revision(),
        3,
        "action invalidation and the action trigger coalesce to one publish"
    );
    assert_eq!(
        view_texts(after_action.views()[0].tree()),
        vec!["value 101".to_owned(), "button:Bump".to_owned()]
    );
    let stale = expect_err(dispatch(&runtime, token, HostValue::Null));
    assert_eq!(stale.code(), RuntimeErrorCode::UiActionRejected);

    let service_value = expect_ok(block_on(runtime.call_service(
        &instance,
        "lua.ui.service",
        HostValue::Null,
    )));
    assert_eq!(
        service_value.get("value").and_then(HostValue::as_i64),
        Some(111)
    );
    let after_service = expect_ok(block_on(
        runtime.wait_ui_snapshot(&instance, after_action.revision()),
    ));
    assert_eq!(after_service.revision(), 4);
    assert_eq!(
        view_texts(after_service.views()[0].tree()),
        vec!["value 111".to_owned(), "button:Bump".to_owned()]
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn multiple_and_private_plugin_views_publish_deterministically_and_refresh_peer_tokens() {
    let runtime = test_runtime();
    let first = expect_ok(block_on(runtime.start_app(
        package("lua.ui.multi.app", MULTI_APP),
        vec![package("lua.ui.multi.panel", MULTI_PANEL_SOURCE)],
    )));
    let second = expect_ok(block_on(runtime.start_app(
        package("lua.ui.multi.app", MULTI_APP),
        vec![package("lua.ui.multi.panel", MULTI_PANEL_SOURCE)],
    )));
    let initial = snapshot(&runtime, &first);
    assert_eq!(initial.revision(), 3);
    assert_eq!(
        snapshot_summary(&initial),
        snapshot_summary(&snapshot(&runtime, &second)),
        "two instances publish the same deterministic view order and content"
    );
    let summary = snapshot_summary(&initial);
    assert_eq!(
        summary
            .iter()
            .map(|(id, slot, title, _)| (id.as_str(), *slot, title.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("alpha.main", UiSlot::Main, Some("Alpha")),
            ("mid.panel", UiSlot::Panel, Some("Panel")),
            ("zeta.status", UiSlot::Status, None),
        ]
    );
    assert_eq!(
        view_texts(initial.views()[0].tree()),
        vec!["app 0".to_owned(), "button:Inc".to_owned()]
    );
    assert_eq!(
        view_texts(initial.views()[1].tree()),
        vec!["panel 0".to_owned(), "button:Inc".to_owned()]
    );
    assert_eq!(
        view_texts(initial.views()[2].tree()),
        vec!["status".to_owned()]
    );

    let app_token = first_action(initial.views()[0].tree());
    let plugin_token = first_action(initial.views()[1].tree());
    expect_ok(dispatch(&runtime, plugin_token, HostValue::Null));
    let after_plugin = snapshot(&runtime, &first);
    assert_eq!(after_plugin.revision(), 4);
    assert_eq!(
        snapshot_summary(&after_plugin)[..3],
        [
            (
                "alpha.main".to_owned(),
                UiSlot::Main,
                Some("Alpha".to_owned()),
                vec!["app 0".to_owned(), "button:Inc".to_owned()],
            ),
            (
                "mid.panel".to_owned(),
                UiSlot::Panel,
                Some("Panel".to_owned()),
                vec!["panel 1".to_owned(), "button:Inc".to_owned()],
            ),
            (
                "zeta.status".to_owned(),
                UiSlot::Status,
                None,
                vec!["status".to_owned()],
            ),
        ]
    );
    let stale_peer = expect_err(dispatch(&runtime, app_token, HostValue::Null));
    assert_eq!(stale_peer.code(), RuntimeErrorCode::UiActionRejected);
    let stale_plugin = expect_err(dispatch(&runtime, plugin_token, HostValue::Null));
    assert_eq!(stale_plugin.code(), RuntimeErrorCode::UiActionRejected);

    let refreshed_app_token = first_action(after_plugin.views()[0].tree());
    expect_ok(dispatch(&runtime, refreshed_app_token, HostValue::Null));
    let after_app = snapshot(&runtime, &first);
    assert_eq!(after_app.revision(), 5);
    let updated = snapshot_summary(&after_app);
    assert_eq!(
        updated[0].3,
        vec!["app 1".to_owned(), "button:Inc".to_owned()]
    );
    assert_eq!(
        updated[1].3,
        vec!["panel 1".to_owned(), "button:Inc".to_owned()]
    );
    expect_ok(block_on(runtime.stop_app(&first)));
    expect_ok(block_on(runtime.stop_app(&second)));
}

#[test]
fn unauthorized_slots_duplicate_ids_and_unknown_slots_fail_closed() {
    let runtime = test_runtime();
    let app = package(
        "lua.ui.slot.app",
        r#"
        freya.ui.view("app.panel", { slot = "panel" }, function()
            return { type = "text", key = "root", text = "app" }
        end)
        "#,
    );
    let unauthorized_plugin = package(
        "lua.ui.slot.plugin",
        r#"
        freya.ui.view("plugin.main", { slot = "main" }, function()
            return { type = "text", key = "root", text = "plugin" }
        end)
        "#,
    );
    let error = expect_err(block_on(runtime.start_app(app, vec![unauthorized_plugin])));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    assert!(
        error.message().contains("UI_SLOT_UNAUTHORIZED"),
        "the stable slot policy code was lost: {}",
        error.message()
    );

    let valid_app = package(
        "lua.ui.clean.app",
        r#"
        freya.ui.view("clean.main", { slot = "main" }, function()
            return { type = "text", key = "root", text = "clean" }
        end)
        "#,
    );
    let clean = expect_ok(block_on(runtime.start_app(valid_app, Vec::new())));
    let snapshot = snapshot(&runtime, &clean);
    assert_eq!(snapshot.revision(), 1);
    assert_eq!(snapshot.views().len(), 1);
    assert_eq!(snapshot.views()[0].contribution_id().as_str(), "clean.main");
    expect_ok(block_on(runtime.stop_app(&clean)));

    let duplicate_app = package(
        "lua.ui.duplicate.app",
        r#"
        freya.ui.view("shared.view", { slot = "panel" }, function()
            return { type = "text", key = "root", text = "app" }
        end)
        "#,
    );
    let duplicate_plugin = package(
        "lua.ui.duplicate.plugin",
        r#"
        freya.ui.view("shared.view", { slot = "sidebar" }, function()
            return { type = "text", key = "root", text = "plugin" }
        end)
        "#,
    );
    let error = expect_err(block_on(
        runtime.start_app(duplicate_app, vec![duplicate_plugin]),
    ));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    assert!(
        error.message().contains("UI_CONTRIBUTION_DUPLICATE"),
        "the stable duplicate policy code was lost: {}",
        error.message()
    );

    let unknown_slot_app = package(
        "lua.ui.unknown-slot",
        r#"
        freya.ui.view("bad.view", { slot = "toast" }, function()
            return { type = "text", key = "root", text = "bad" }
        end)
        "#,
    );
    let error = expect_err(block_on(runtime.start_app(unknown_slot_app, Vec::new())));
    assert!(
        error.message().contains("toast") || error.message().contains("slot"),
        "the unknown slot rejection was lost: {}",
        error.message()
    );
}

#[test]
fn a_failed_view_render_keeps_the_last_committed_tree_until_recovery() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.failing.app", FAILING_VIEW_APP), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 1);
    assert_eq!(
        view_texts(initial.views()[0].tree()),
        vec!["mode good".to_owned(), "button:Switch".to_owned()]
    );
    let token = first_action(initial.views()[0].tree());

    expect_ok(dispatch(&runtime, token, mode_argument("invalid")));
    assert_eq!(
        snapshot(&runtime, &instance),
        initial,
        "an invalid tree keeps the last valid snapshot and revision"
    );

    expect_ok(dispatch(&runtime, token, mode_argument("error")));
    assert_eq!(
        snapshot(&runtime, &instance),
        initial,
        "a Lua view error keeps the last valid snapshot and revision"
    );

    expect_ok(dispatch(&runtime, token, mode_argument("good")));
    let recovered = snapshot(&runtime, &instance);
    assert_eq!(recovered.revision(), 2);
    assert_eq!(
        view_texts(recovered.views()[0].tree()),
        vec!["mode good".to_owned(), "button:Switch".to_owned()]
    );
    let stale = expect_err(dispatch(&runtime, token, mode_argument("good")));
    assert_eq!(stale.code(), RuntimeErrorCode::UiActionRejected);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

const REJECT_INVALIDATE_APP: &str = r#"
freya.app.command("bad", function()
    freya.ui.invalidate("missing.view")
    return { ok = true }
end)
freya.ui.view("app.main", { slot = "main" }, function()
    return { type = "text", key = "root", text = "app" }
end)
"#;

const REJECT_INVALIDATE_PLUGIN: &str = r#"
freya.context.register_service("lua.ui.cross.service", function()
    freya.ui.invalidate("app.main")
    return { ok = true }
end)
freya.ui.view("plugin.panel", { slot = "panel" }, function()
    return { type = "text", key = "root", text = "plugin" }
end)
"#;

#[test]
fn invalidations_reject_unknown_views_and_foreign_plugin_ownership() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(runtime.start_app(
        package("lua.ui.reject-invalidate.app", REJECT_INVALIDATE_APP),
        vec![package(
            "lua.ui.reject-invalidate.plugin",
            REJECT_INVALIDATE_PLUGIN,
        )
        .provide("lua.ui.cross.service")],
    )));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 2);
    assert_eq!(initial.views().len(), 2);

    let missing = expect_err(block_on(runtime.run(&instance, "bad", HostValue::Null)));
    assert_eq!(missing.code(), RuntimeErrorCode::LuaFailed);
    assert!(
        missing.message().contains("UI_VIEW_NOT_FOUND"),
        "the structured view-not-found code was lost: {}",
        missing.message()
    );
    assert!(
        missing.message().contains("missing.view"),
        "the rejected view id was lost: {}",
        missing.message()
    );

    let foreign = expect_err(block_on(runtime.call_service(
        &instance,
        "lua.ui.cross.service",
        HostValue::Null,
    )));
    assert_eq!(foreign.code(), RuntimeErrorCode::LuaFailed);
    assert!(
        foreign.message().contains("UI_VIEW_NOT_FOUND"),
        "the structured ownership rejection code was lost: {}",
        foreign.message()
    );
    assert!(
        foreign.message().contains("app.main"),
        "the rejected view id was lost: {}",
        foreign.message()
    );
    assert_eq!(
        snapshot(&runtime, &instance),
        initial,
        "rejected invalidations must not commit a revision"
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn stopping_an_app_with_real_views_wakes_waiters_and_revokes_snapshot_tokens() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.stop.app", ACTION_APP), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 1);
    let token = first_action(initial.views()[0].tree());

    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    let mut waiter = Box::pin(runtime.wait_ui_snapshot(&instance, initial.revision()));
    assert!(
        matches!(waiter.as_mut().poll(&mut context), Poll::Pending),
        "the waiter must park on the published revision"
    );
    let report = expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(report.scope_closed());
    match waiter.as_mut().poll(&mut context) {
        Poll::Ready(Err(error)) => {
            assert_eq!(error.code(), RuntimeErrorCode::InstanceStopped)
        }
        Poll::Ready(Ok(snapshot)) => panic!(
            "a stopped instance delivered snapshot revision {}",
            snapshot.revision()
        ),
        Poll::Pending => panic!("stopping did not wake the parked snapshot waiter"),
    }
    assert_eq!(
        expect_err(runtime.ui_snapshot(&instance)).code(),
        RuntimeErrorCode::InstanceNotFound
    );
    let rejected = expect_err(dispatch(&runtime, token, text_argument("hi")));
    assert_eq!(rejected.code(), RuntimeErrorCode::UiActionRejected);
}
