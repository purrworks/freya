//! End-to-end Lua UI staging, slot authorization, isolation and lifecycle tests.
//!
//! These tests drive the public `RuntimeHandle` surface with real Lua packages.
//! They assert that staged view and action contributions stay invisible until a
//! kernel activation commits, failed activations leave no authority behind,
//! slot and duplicate policy fail closed, app instances and realms keep their
//! snapshots, tokens and invalidations isolated, invalid views or failing
//! actions never corrupt a healthy sibling, and stopping or abandoning an app
//! discards pending work without deadlocking a realm.

mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    HostValue, LuaPackage, PackageSource, RealmLimits, Runtime, RuntimeError, RuntimeErrorCode,
    RuntimeHandle, UiActionRequest, UiActionToken, UiNode, UiSlot, UiSnapshot, UiTree,
};
use purr_kit::inference::Provider;

use common::{block_on, expect_ok};

const VIEW_APP: &str = r#"
local count = 0
freya.ui.view("chat.main", { slot = "main", title = "Chat" }, function(context)
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "count", text = "count " .. count },
            {
                type = "button",
                key = "send",
                label = "Send",
                action = "send"
            }
        }
    }
end)
freya.ui.action("chat.main", "send", function(arguments)
    count = count + 1
    return { count = count }
end)
"#;

const SLOT_APP: &str = r#"
freya.ui.view("slots.main", { slot = "main", title = "Main" }, function(context)
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "which", text = context.view .. ":" .. context.slot },
            { type = "button", key = "go", label = "Go", action = "go" }
        }
    }
end)
freya.ui.action("slots.main", "go", function()
    return { ok = true }
end)
freya.ui.view("slots.sidebar", { slot = "sidebar" }, function()
    return { type = "text", key = "root", text = "sidebar" }
end)
freya.ui.view("slots.panel", { slot = "panel" }, function()
    return { type = "text", key = "root", text = "panel" }
end)
freya.ui.view("slots.status", { slot = "status" }, function()
    return { type = "text", key = "root", text = "status" }
end)
"#;

const SLOT_PLUGIN: &str = r#"
freya.ui.view("plugin.sidebar", { slot = "sidebar" }, function()
    return { type = "text", key = "root", text = "plugin sidebar" }
end)
freya.ui.view("plugin.panel", { slot = "panel", title = "Plugin" }, function()
    return { type = "text", key = "root", text = "plugin panel" }
end)
freya.ui.view("plugin.status", { slot = "status" }, function()
    return { type = "text", key = "root", text = "plugin status" }
end)
"#;

const ISOLATION_APP: &str = r#"
local tag = "unknown"
local count = 0
freya.context.register_service("iso.service", function()
    count = count + 1
    freya.ui.invalidate("iso.main")
    return { count = count, tag = tag }
end)
freya.app.command("set_tag", function(input)
    tag = input.tag
    freya.ui.invalidate("iso.main")
    return { tag = tag }
end)
freya.events.on("iso.refresh", function(event)
    tag = event.payload
    freya.ui.invalidate("iso.main")
    freya.ui.invalidate("iso.main")
    freya.ui.invalidate("iso.main")
end)
freya.ui.view("iso.main", { slot = "main", title = "Iso" }, function(context)
    return {
        type = "column",
        key = "root",
        children = {
            {
                type = "text",
                key = "state",
                text = tag .. ":" .. count .. "@" .. context.instance
            },
            { type = "button", key = "inc", label = "Inc", action = "inc" }
        }
    }
end)
freya.ui.action("iso.main", "inc", function()
    count = count + 1
    return { count = count }
end)
"#;

const PAYLOAD_APP: &str = r#"
local last_text = "none"
freya.ui.view("payload.main", { slot = "main", title = "Payload" }, function(context)
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "values", text = last_text },
            {
                type = "text",
                key = "ctx",
                text = context.instance .. "|" .. context.view .. "|" .. context.slot .. "|" .. context.plugin
            },
            { type = "button", key = "apply", label = "Apply", action = "apply" }
        }
    }
end)
freya.ui.action("payload.main", "apply", function(arguments)
    last_text = string.format(
        "%s|%d|%.1f|%s|%s|%s|%s",
        arguments.text,
        arguments.count,
        arguments.ratio,
        tostring(arguments.flag),
        arguments.nested.label,
        table.concat(arguments.nested.list, ","),
        tostring(arguments.optional == nil)
    )
    return { applied = true }
end)
"#;

const INVALID_VIEW_APP: &str = r#"
local mode = "good"
local other = 0
freya.ui.view("main.view", { slot = "main" }, function()
    if mode == "error" then
        error("view exploded")
    end
    if mode == "unknown_type" then
        return { type = "canvas", key = "root" }
    end
    if mode == "unknown_field" then
        return { type = "text", key = "root", text = "x", bogus = "x" }
    end
    if mode == "unknown_style_key" then
        return { type = "text", key = "root", text = "x", style = { ghost = "small" } }
    end
    if mode == "unknown_style_token" then
        return { type = "text", key = "root", text = "x", style = { gap = "huge" } }
    end
    if mode == "oversize" then
        return { type = "text", key = "root", text = string.rep("a", 70000) }
    end
    if mode == "cycle" then
        local value = {}
        value.self = value
        return value
    end
    if mode == "function" then
        return function() end
    end
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "mode", text = "mode " .. mode },
            { type = "button", key = "set", label = "Set", action = "set" }
        }
    }
end)
freya.ui.action("main.view", "set", function(arguments)
    mode = arguments.mode
    return { mode = mode }
end)
freya.ui.view("side.view", { slot = "status" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "other", text = "other " .. other },
            { type = "button", key = "bump", label = "Bump", action = "bump" }
        }
    }
end)
freya.ui.action("side.view", "bump", function()
    other = other + 1
    return { other = other }
end)
"#;

const ACTION_ERROR_APP: &str = r#"
local count = 0
freya.ui.view("error.main", { slot = "main" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "count", text = "count " .. count },
            { type = "button", key = "explode", label = "Explode", action = "explode" },
            { type = "button", key = "bad", label = "Bad", action = "bad" },
            { type = "button", key = "bump", label = "Bump", action = "bump" }
        }
    }
end)
freya.ui.action("error.main", "explode", function()
    error("action exploded")
end)
freya.ui.action("error.main", "bad", function()
    return function() end
end)
freya.ui.action("error.main", "bump", function()
    count = count + 1
    return { count = count }
end)
"#;

const FAILED_INITIAL_VIEW_APP: &str = r#"
local mode = "invalid"
freya.app.command("recover", function()
    mode = "good"
    freya.ui.invalidate("initial.main")
    return { recovered = true }
end)
freya.ui.view("initial.main", { slot = "main" }, function()
    if mode == "invalid" then
        return { type = "canvas", key = "root" }
    end
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "mode", text = "mode " .. mode },
            { type = "button", key = "go", label = "Go", action = "go" }
        }
    }
end)
freya.ui.action("initial.main", "go", function()
    return { ok = true }
end)
"#;

const SELF_INVALIDATING_APP: &str = r#"
local renders = 0
local applied = 0
freya.context.register_service("ui.renders", function()
    return { renders = renders }
end)
freya.ui.view("loop.main", { slot = "main" }, function(context)
    renders = renders + 1
    if renders == 1 then
        freya.ui.invalidate("loop.main")
    end
    return {
        type = "column",
        key = "root",
        children = {
            {
                type = "text",
                key = "count",
                text = "renders " .. renders .. " applied " .. applied .. " " .. context.view
            },
            { type = "button", key = "apply", label = "Apply", action = "apply" }
        }
    }
end)
freya.ui.action("loop.main", "apply", function()
    applied = applied + 1
    freya.ui.invalidate("loop.main")
    freya.ui.invalidate("loop.main")
    return { applied = applied }
end)
"#;

const FAILED_REALM_APP: &str = r#"
local mode = "good"
local count = 0
freya.ui.view("fail.main", { slot = "main" }, function()
    if mode == "spin" then
        while true do end
    end
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "mode", text = "mode " .. mode },
            { type = "button", key = "spin", label = "Spin", action = "spin" },
            { type = "button", key = "ok", label = "Ok", action = "ok" }
        }
    }
end)
freya.ui.action("fail.main", "spin", function()
    mode = "spin"
    return { mode = mode }
end)
freya.ui.action("fail.main", "ok", function()
    count = count + 1
    return { count = count }
end)
"#;

fn expect_err<T, E>(result: Result<T, E>) -> E {
    match result {
        Ok(_) => panic!("expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn expect_code(result: Result<(), RuntimeError>, code: RuntimeErrorCode, context: &str) {
    match result {
        Ok(()) => panic!("{context}: expected {code}, got success"),
        Err(error) => assert_eq!(error.code(), code, "{context}: {error}"),
    }
}

fn test_runtime() -> Runtime {
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "hi"));
    Runtime::new(Provider::new(Arc::new(generator)))
}

fn limited_runtime() -> Runtime {
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "hi"));
    let limits = RealmLimits {
        max_instructions: 20_000,
        instruction_check_interval: 200,
        ..RealmLimits::default()
    };
    expect_ok(Runtime::with_lua_limits(
        Provider::new(Arc::new(generator)),
        limits,
    ))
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
    match walk(tree.root()) {
        Some(token) => token,
        None => panic!("the view tree has no action node"),
    }
}

fn labelled_action(tree: &UiTree, label: &str) -> UiActionToken {
    fn walk(node: &UiNode, label: &str) -> Option<UiActionToken> {
        match node {
            UiNode::Column { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Panel { children, .. }
            | UiNode::Scroll { children, .. } => {
                children.iter().find_map(|child| walk(child, label))
            }
            UiNode::Button {
                action,
                label: node_label,
                ..
            } if node_label == label => Some(*action),
            _ => None,
        }
    }
    match walk(tree.root(), label) {
        Some(token) => token,
        None => panic!("the view tree has no action button labelled `{label}`"),
    }
}

fn snapshot(runtime: &Runtime, instance: &freya_runtime::AppInstanceId) -> UiSnapshot {
    expect_ok(runtime.ui_snapshot(instance))
}

fn dispatch(
    runtime: &RuntimeHandle,
    token: UiActionToken,
    values: HostValue,
) -> Result<(), RuntimeError> {
    block_on(runtime.dispatch_ui_action(UiActionRequest::new(token, values)))
}

fn dispatch_null(runtime: &RuntimeHandle, token: UiActionToken) -> Result<(), RuntimeError> {
    dispatch(runtime, token, HostValue::Null)
}

fn mode_values(mode: &str) -> HostValue {
    HostValue::map([("mode".to_owned(), HostValue::String(mode.to_owned()))])
}

#[test]
fn failed_activations_leave_no_partial_ui_and_staged_actions_are_unreachable() {
    let runtime = test_runtime();
    let failing_cases = [
        (
            r#"
            freya.ui.view("chat.main", { slot = "main" }, function()
                return { type = "text", key = "root", text = "staged" }
            end)
            freya.ui.action("chat.main", "send", function()
                return { sent = true }
            end)
            error("activation failed after staging UI")
            "#,
            "PACKAGE_INVALID",
        ),
        (
            r#"
            freya.ui.view("chat.main", { slot = "main" }, function()
                return { type = "text", key = "root", text = "staged" }
            end)
            freya.ui.action("chat.main", "send", function()
                return { sent = true }
            end)
            freya.ui.view("chat.main", { slot = "panel" }, function()
                return { type = "text", key = "root", text = "duplicate" }
            end)
            "#,
            "REGISTRATION_INVALID",
        ),
        (
            r#"
            freya.ui.view("chat.main", { slot = "main" }, function()
                return { type = "text", key = "root", text = "staged" }
            end)
            freya.ui.view("second.view", { slot = "panel" }, 42)
            "#,
            "REGISTRATION_INVALID",
        ),
        (
            r#"
            freya.ui.view("chat.main", { slot = "toast" }, function()
                return { type = "text", key = "root", text = "staged" }
            end)
            "#,
            "REGISTRATION_INVALID",
        ),
    ];

    for (index, (source, expected_code)) in failing_cases.iter().enumerate() {
        let app = package(&format!("lua.ui.fail.{index}"), source);
        let error = expect_err(block_on(runtime.start_app(app, Vec::new())));
        assert!(
            error.message().contains(expected_code),
            "the structured Lua host code `{expected_code}` was lost: {}",
            error.message()
        );
        assert!(
            error.message().contains("lua.ui.fail.")
                || error.message().contains("activation")
                || error.message().contains("staged")
                || error.message().contains("registration")
                || error.message().contains("slot"),
            "the failure reason was lost: {}",
            error.message()
        );
    }

    // No failed activation may have left a claim or snapshot behind: a clean
    // app using the same view and action ids renders revision 1 and actions work.
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.fail.clean", VIEW_APP), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 1);
    assert_eq!(initial.views().len(), 1);
    assert_eq!(initial.views()[0].contribution_id().as_str(), "chat.main");
    let token = first_action(initial.views()[0].tree());
    expect_ok(dispatch_null(&runtime, token));
    let after = snapshot(&runtime, &instance);
    assert_eq!(after.revision(), 2);
    assert_eq!(
        view_texts(after.views()[0].tree()),
        vec!["count 1".to_owned(), "button:Send".to_owned()]
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn views_with_a_failed_initial_render_publish_nothing_until_invalidation() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(runtime.start_app(
        package("lua.ui.failed-initial", FAILED_INITIAL_VIEW_APP),
        Vec::new(),
    )));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 0);
    assert!(
        initial.views().is_empty(),
        "a failed initial render must not publish a tree or a token"
    );

    expect_ok(block_on(runtime.run(&instance, "recover", HostValue::Null)));
    let recovered = expect_ok(block_on(
        runtime.wait_ui_snapshot(&instance, initial.revision()),
    ));
    assert_eq!(recovered.revision(), 1);
    assert_eq!(recovered.views().len(), 1);
    assert_eq!(
        view_texts(recovered.views()[0].tree()),
        vec!["mode good".to_owned(), "button:Go".to_owned()]
    );
    let token = first_action(recovered.views()[0].tree());
    expect_ok(dispatch_null(&runtime, token));
    assert_eq!(snapshot(&runtime, &instance).revision(), 2);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn app_and_private_plugin_slot_roles_and_duplicate_ids_fail_closed() {
    let runtime = test_runtime();
    let healthy = expect_ok(block_on(runtime.start_app(
        package("lua.ui.slots.app", SLOT_APP),
        vec![package("lua.ui.slots.plugin", SLOT_PLUGIN)],
    )));
    let initial = snapshot(&runtime, &healthy);
    assert_eq!(initial.revision(), 7);
    let summary: Vec<(String, UiSlot)> = initial
        .views()
        .iter()
        .map(|view| (view.contribution_id().as_str().to_owned(), view.slot()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("plugin.panel".to_owned(), UiSlot::Panel),
            ("plugin.sidebar".to_owned(), UiSlot::Sidebar),
            ("plugin.status".to_owned(), UiSlot::Status),
            ("slots.main".to_owned(), UiSlot::Main),
            ("slots.panel".to_owned(), UiSlot::Panel),
            ("slots.sidebar".to_owned(), UiSlot::Sidebar),
            ("slots.status".to_owned(), UiSlot::Status),
        ],
        "an app may use every slot and a private plugin may use every non-main slot"
    );
    let main_index = initial
        .views()
        .iter()
        .position(|view| view.contribution_id().as_str() == "slots.main")
        .unwrap_or_else(|| panic!("the main view was not published"));
    assert_eq!(
        view_texts(initial.views()[main_index].tree()),
        vec!["slots.main:main".to_owned(), "button:Go".to_owned()]
    );
    let healthy_token = first_action(initial.views()[main_index].tree());

    let unauthorized = package(
        "lua.ui.slots.unauthorized",
        r#"
        freya.ui.view("private.main", { slot = "main" }, function()
            return { type = "text", key = "root", text = "private main" }
        end)
        "#,
    );
    let error = expect_err(block_on(
        runtime.start_app(package("lua.ui.slots.host", SLOT_APP), vec![unauthorized]),
    ));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    assert!(
        error.message().contains("UI_SLOT_UNAUTHORIZED"),
        "the stable unauthorized-slot policy code was lost: {}",
        error.message()
    );
    assert!(
        error.message().contains("private.main"),
        "the rejected view id was lost: {}",
        error.message()
    );

    let duplicate_plugin = package(
        "lua.ui.slots.duplicate",
        r#"
        freya.ui.view("slots.main", { slot = "panel" }, function()
            return { type = "text", key = "root", text = "duplicate" }
        end)
        "#,
    );
    let error = expect_err(block_on(runtime.start_app(
        package("lua.ui.slots.duplicate-host", SLOT_APP),
        vec![duplicate_plugin],
    )));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    assert!(
        error.message().contains("UI_CONTRIBUTION_DUPLICATE"),
        "the stable duplicate-contribution policy code was lost: {}",
        error.message()
    );

    let first_plugin = package(
        "lua.ui.slots.first",
        r#"
        freya.ui.view("shared.panel", { slot = "sidebar" }, function()
            return { type = "text", key = "root", text = "first" }
        end)
        "#,
    );
    let second_plugin = package(
        "lua.ui.slots.second",
        r#"
        freya.ui.view("shared.panel", { slot = "panel" }, function()
            return { type = "text", key = "root", text = "second" }
        end)
        "#,
    );
    let error = expect_err(block_on(runtime.start_app(
        package(
            "lua.ui.slots.plain",
            r#"freya.app.command("ping", function() return 1 end)"#,
        ),
        vec![first_plugin, second_plugin],
    )));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    assert!(
        error.message().contains("UI_CONTRIBUTION_DUPLICATE"),
        "two activations claiming one id must fail closed: {}",
        error.message()
    );

    let unknown_slot = package(
        "lua.ui.slots.unknown",
        r#"
        freya.ui.view("bad.view", { slot = "toast" }, function()
            return { type = "text", key = "root", text = "bad" }
        end)
        "#,
    );
    let error = expect_err(block_on(runtime.start_app(unknown_slot, Vec::new())));
    assert!(
        error.message().contains("toast") || error.message().contains("slot"),
        "the unknown slot rejection was lost: {}",
        error.message()
    );

    assert_eq!(
        snapshot(&runtime, &healthy),
        initial,
        "failed sibling starts must not disturb an existing instance"
    );
    expect_ok(dispatch_null(&runtime, healthy_token));
    let after = snapshot(&runtime, &healthy);
    assert_eq!(after.revision(), 8);
    expect_ok(block_on(runtime.stop_app(&healthy)));
}

#[test]
fn action_payloads_preserve_host_values_and_view_context() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.payload", PAYLOAD_APP), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 1);
    let token = first_action(initial.views()[0].tree());
    let payload = HostValue::map([
        ("text".to_owned(), HostValue::from("hello")),
        ("count".to_owned(), HostValue::Integer(7)),
        ("ratio".to_owned(), HostValue::Float(2.5)),
        ("flag".to_owned(), HostValue::Bool(true)),
        ("optional".to_owned(), HostValue::Null),
        (
            "nested".to_owned(),
            HostValue::map([
                ("label".to_owned(), HostValue::from("nested")),
                (
                    "list".to_owned(),
                    HostValue::Array(vec![HostValue::from("a"), HostValue::from("b")]),
                ),
            ]),
        ),
    ]);
    expect_ok(dispatch(&runtime, token, payload));
    let rendered = snapshot(&runtime, &instance);
    assert_eq!(rendered.revision(), 2);
    let texts = view_texts(rendered.views()[0].tree());
    assert_eq!(
        texts[0], "hello|7|2.5|true|nested|a,b|true",
        "tables, strings, integers, floats, booleans and nulls must cross intact"
    );
    assert_eq!(
        texts[1],
        format!("{}|payload.main|main|lua.ui.payload", instance.as_str()),
        "the view callback receives its instance, view, slot and plugin context"
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn two_instances_isolate_snapshots_revisions_tokens_and_invalidation() {
    let runtime = test_runtime();
    let app = package("lua.ui.isolated.app", ISOLATION_APP).provide("iso.service");
    let first = expect_ok(block_on(runtime.start_app(app.clone(), Vec::new())));
    let second = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let first_initial = snapshot(&runtime, &first);
    let second_initial = snapshot(&runtime, &second);
    assert_eq!(first_initial.revision(), 1);
    assert_eq!(second_initial.revision(), 1);
    assert_eq!(
        view_texts(first_initial.views()[0].tree())[0],
        format!("unknown:0@{}", first.as_str())
    );
    assert_eq!(
        view_texts(second_initial.views()[0].tree())[0],
        format!("unknown:0@{}", second.as_str())
    );
    let first_token = first_action(first_initial.views()[0].tree());
    let second_token = first_action(second_initial.views()[0].tree());
    assert_ne!(first_token, second_token);

    // An action dispatched through instance A's token only mutates A's realm.
    expect_ok(dispatch_null(&runtime, first_token));
    let first_after_action = snapshot(&runtime, &first);
    assert_eq!(first_after_action.revision(), 2);
    assert_eq!(
        view_texts(first_after_action.views()[0].tree())[0],
        format!("unknown:1@{}", first.as_str())
    );
    assert_eq!(
        snapshot(&runtime, &second),
        second_initial,
        "dispatching instance A's action token must not touch instance B"
    );
    expect_ok(dispatch_null(&runtime, second_token));
    let second_after_action = snapshot(&runtime, &second);
    assert_eq!(second_after_action.revision(), 2);
    assert_eq!(
        view_texts(second_after_action.views()[0].tree())[0],
        format!("unknown:1@{}", second.as_str())
    );

    let tag_values = HostValue::map([("tag".to_owned(), HostValue::from("alpha"))]);
    expect_ok(block_on(runtime.run(&first, "set_tag", tag_values)));
    let first_after_command = expect_ok(block_on(runtime.wait_ui_snapshot(&first, 2)));
    assert_eq!(first_after_command.revision(), 3);
    assert_eq!(
        view_texts(first_after_command.views()[0].tree())[0],
        format!("alpha:1@{}", first.as_str())
    );
    assert_eq!(
        snapshot(&runtime, &second),
        second_after_action,
        "a command invalidation in instance A must not reach instance B"
    );

    let invoked = expect_ok(block_on(runtime.emit(
        &second,
        "iso.refresh",
        HostValue::from("beta"),
    )));
    assert_eq!(invoked, 1);
    let second_after_event = expect_ok(block_on(runtime.wait_ui_snapshot(&second, 2)));
    assert_eq!(
        second_after_event.revision(),
        3,
        "three invalidations in one event callback must coalesce to one revision"
    );
    assert_eq!(
        view_texts(second_after_event.views()[0].tree())[0],
        format!("beta:1@{}", second.as_str())
    );
    assert_eq!(
        snapshot(&runtime, &first),
        first_after_command,
        "an event invalidation in instance B must not reach instance A"
    );

    let service_value = expect_ok(block_on(runtime.call_service(
        &first,
        "iso.service",
        HostValue::Null,
    )));
    assert_eq!(
        service_value.get("count").and_then(HostValue::as_i64),
        Some(2)
    );
    let first_after_service = expect_ok(block_on(runtime.wait_ui_snapshot(&first, 3)));
    assert_eq!(first_after_service.revision(), 4);
    assert_eq!(
        view_texts(first_after_service.views()[0].tree())[0],
        format!("alpha:2@{}", first.as_str())
    );
    assert_eq!(
        snapshot(&runtime, &second),
        second_after_event,
        "a service invalidation in instance A must not reach instance B"
    );

    let latest_first_token = first_action(first_after_service.views()[0].tree());
    let latest_second_token = first_action(second_after_event.views()[0].tree());
    let saved_first_runtime = runtime
        .app_runtime(&first)
        .unwrap_or_else(|| panic!("the first app runtime was not exposed"));
    expect_ok(block_on(runtime.stop_app(&first)));
    assert!(!saved_first_runtime.is_active());
    assert!(saved_first_runtime.view_ids().is_empty());
    assert!(saved_first_runtime.action_names("iso.main").is_empty());

    expect_code(
        dispatch_null(&runtime, latest_first_token),
        RuntimeErrorCode::UiActionRejected,
        "stopped instance A action token",
    );
    assert_eq!(
        snapshot(&runtime, &second),
        second_after_event,
        "a rejected token from stopped instance A must not invoke instance B's Lua"
    );
    expect_ok(dispatch_null(&runtime, latest_second_token));
    let second_after_stop = snapshot(&runtime, &second);
    assert_eq!(second_after_stop.revision(), 4);
    assert_eq!(
        view_texts(second_after_stop.views()[0].tree())[0],
        format!("beta:2@{}", second.as_str())
    );
    expect_ok(block_on(runtime.stop_app(&second)));
}

#[test]
fn invalid_and_erroring_views_keep_the_last_tree_and_siblings_healthy() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.invalid", INVALID_VIEW_APP), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 2);
    assert_eq!(initial.views().len(), 2);
    let main_token = first_action(initial.views()[0].tree());
    let side_token = first_action(initial.views()[1].tree());

    for mode in [
        "error",
        "unknown_type",
        "unknown_field",
        "unknown_style_key",
        "unknown_style_token",
        "oversize",
        "cycle",
        "function",
    ] {
        expect_ok(dispatch(&runtime, main_token, mode_values(mode)));
        assert_eq!(
            snapshot(&runtime, &instance),
            initial,
            "mode `{mode}` must keep the last valid snapshot and revision"
        );
    }

    // A failing view in one contribution must not revoke an unrelated token.
    expect_ok(dispatch_null(&runtime, side_token));
    let after_side = snapshot(&runtime, &instance);
    assert_eq!(after_side.revision(), 3);
    assert_eq!(
        view_texts(after_side.views()[1].tree()),
        vec!["other 1".to_owned(), "button:Bump".to_owned()]
    );
    assert_eq!(
        view_texts(after_side.views()[0].tree()),
        vec!["mode good".to_owned(), "button:Set".to_owned()],
        "the healthy sibling must keep the last valid tree of the failing view"
    );
    expect_code(
        dispatch(&runtime, main_token, mode_values("good")),
        RuntimeErrorCode::UiActionRejected,
        "stale main token after the sibling published",
    );

    let refreshed_main = first_action(after_side.views()[0].tree());
    expect_ok(dispatch(&runtime, refreshed_main, mode_values("good")));
    let recovered = snapshot(&runtime, &instance);
    assert_eq!(recovered.revision(), 4);
    assert_eq!(
        view_texts(recovered.views()[0].tree()),
        vec!["mode good".to_owned(), "button:Set".to_owned()]
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn undeclared_action_references_reject_the_whole_view_tree() {
    let runtime = test_runtime();
    let source = r#"
    local mode = "good"
    freya.ui.view("declare.main", { slot = "main" }, function()
        if mode == "undeclared" then
            return {
                type = "column",
                key = "root",
                children = {
                    { type = "text", key = "label", text = "unreachable" },
                    { type = "button", key = "ghost", label = "Ghost", action = "not_registered" }
                }
            }
        end
        return {
            type = "column",
            key = "root",
            children = {
                { type = "text", key = "mode", text = "mode " .. mode },
                { type = "button", key = "set", label = "Set", action = "set" }
            }
        }
    end)
    freya.ui.action("declare.main", "set", function(arguments)
        mode = arguments.mode
        return { mode = mode }
    end)
    "#;
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.declared-action", source), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 1);
    let token = first_action(initial.views()[0].tree());

    expect_ok(dispatch(&runtime, token, mode_values("undeclared")));
    assert_eq!(
        snapshot(&runtime, &instance),
        initial,
        "a tree referencing an action the view never declared must be rejected fail-closed"
    );
    expect_ok(dispatch(&runtime, token, mode_values("good")));
    let recovered = snapshot(&runtime, &instance);
    assert_eq!(recovered.revision(), 2);
    assert_eq!(
        view_texts(recovered.views()[0].tree()),
        vec!["mode good".to_owned(), "button:Set".to_owned()]
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn action_failures_are_structured_and_keep_the_realm_usable() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(runtime.start_app(
        package("lua.ui.action-errors", ACTION_ERROR_APP),
        Vec::new(),
    )));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 1);
    let explode = labelled_action(initial.views()[0].tree(), "Explode");
    let bad = labelled_action(initial.views()[0].tree(), "Bad");
    let bump = labelled_action(initial.views()[0].tree(), "Bump");

    let error = expect_err(dispatch_null(&runtime, explode));
    assert_eq!(error.code(), RuntimeErrorCode::UiActionFailed);
    assert!(
        error.message().contains("action exploded"),
        "the Lua action error text was lost: {}",
        error.message()
    );
    let invalid_error = expect_err(dispatch_null(&runtime, bad));
    assert_eq!(invalid_error.code(), RuntimeErrorCode::UiActionFailed);
    assert!(
        invalid_error.message().contains("invalid value")
            || invalid_error.message().contains("function"),
        "the invalid action return reason was lost: {}",
        invalid_error.message()
    );
    assert_eq!(
        snapshot(&runtime, &instance),
        initial,
        "a failed action must not publish a revision"
    );

    expect_ok(dispatch_null(&runtime, bump));
    let after = snapshot(&runtime, &instance);
    assert_eq!(after.revision(), 2);
    assert_eq!(
        view_texts(after.views()[0].tree()),
        vec![
            "count 1".to_owned(),
            "button:Explode".to_owned(),
            "button:Bad".to_owned(),
            "button:Bump".to_owned()
        ]
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn invalidating_from_a_view_callback_and_an_action_callback_never_deadlocks() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(runtime.start_app(
        package("lua.ui.self-invalidate", SELF_INVALIDATING_APP).provide("ui.renders"),
        Vec::new(),
    )));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(
        initial.revision(),
        1,
        "a view's self-invalidation must discard the stale generation and publish once"
    );
    assert_eq!(
        view_texts(initial.views()[0].tree()),
        vec![
            "renders 2 applied 0 loop.main".to_owned(),
            "button:Apply".to_owned()
        ]
    );
    let renders = expect_ok(block_on(runtime.call_service(
        &instance,
        "ui.renders",
        HostValue::Null,
    )));
    assert_eq!(renders.get("renders").and_then(HostValue::as_i64), Some(2));

    let token = first_action(initial.views()[0].tree());
    expect_ok(dispatch_null(&runtime, token));
    let after = snapshot(&runtime, &instance);
    assert_eq!(
        after.revision(),
        2,
        "action self-invalidations must coalesce into one published revision"
    );
    let texts = view_texts(after.views()[0].tree());
    assert!(
        texts[0].starts_with("renders "),
        "the view text lost its render marker: {texts:?}"
    );
    assert!(
        texts[0].contains("applied 1 loop.main"),
        "the action state did not reach the rendered tree: {texts:?}"
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn a_failed_realm_is_isolated_and_stopping_it_does_not_corrupt_siblings() {
    let runtime = limited_runtime();
    let first = expect_ok(block_on(runtime.start_app(
        package("lua.ui.failed-realm.first", FAILED_REALM_APP),
        Vec::new(),
    )));
    let second = expect_ok(block_on(runtime.start_app(
        package("lua.ui.failed-realm.second", FAILED_REALM_APP),
        Vec::new(),
    )));
    let first_initial = snapshot(&runtime, &first);
    let second_initial = snapshot(&runtime, &second);
    assert_eq!(first_initial.revision(), 1);
    assert_eq!(second_initial.revision(), 1);
    let first_spin = labelled_action(first_initial.views()[0].tree(), "Spin");
    let first_ok = labelled_action(first_initial.views()[0].tree(), "Ok");
    let second_ok = labelled_action(second_initial.views()[0].tree(), "Ok");

    expect_ok(dispatch_null(&runtime, first_spin));
    assert_eq!(
        snapshot(&runtime, &first),
        first_initial,
        "a realm terminated by a resource limit keeps its last valid tree"
    );
    expect_code(
        dispatch_null(&runtime, first_ok),
        RuntimeErrorCode::UiActionRejected,
        "action token of a failed realm",
    );
    assert_eq!(
        snapshot(&runtime, &second),
        second_initial,
        "terminating one realm must not touch a sibling instance"
    );
    expect_ok(dispatch_null(&runtime, second_ok));
    let second_after = snapshot(&runtime, &second);
    assert_eq!(second_after.revision(), 2);
    assert_eq!(
        view_texts(second_after.views()[0].tree())[0],
        "mode good".to_owned()
    );

    let report = expect_ok(block_on(runtime.stop_app(&first)));
    assert!(report.scope_closed());
    expect_code(
        dispatch_null(&runtime, second_ok),
        RuntimeErrorCode::UiActionRejected,
        "stale second token after its own re-render",
    );
    let refreshed_second = labelled_action(second_after.views()[0].tree(), "Ok");
    expect_ok(dispatch_null(&runtime, refreshed_second));
    assert_eq!(snapshot(&runtime, &second).revision(), 3);
    expect_ok(block_on(runtime.stop_app(&second)));
}

#[test]
fn dropping_start_app_mid_render_discards_the_late_result() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = mpsc::channel();
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "late"))
        .with_gate(gate.clone())
        .with_entry_signal(entered_tx);
    let runtime = Runtime::new(Provider::new(Arc::new(generator)));
    let handle = runtime.handle();
    let slow_app = package(
        "lua.ui.dropped-start",
        r#"
        freya.ui.view("gated.main", { slot = "main" }, function()
            local reply = freya.llm.generate({ prompt = "hold", model = "scripted/model" })
            return { type = "text", key = "root", text = "late " .. reply.text }
        end)
        "#,
    );
    let (notify_tx, notify_rx) = tokio::sync::oneshot::channel();
    let signal_thread = std::thread::spawn(move || {
        let entered = entered_rx.recv_timeout(Duration::from_secs(10)).is_ok();
        let _sent = notify_tx.send(entered);
    });

    let mut start = Box::pin(handle.start_app(slow_app, Vec::new()));
    let entered = block_on(async {
        tokio::select! {
            result = &mut start => panic!("the gated start unexpectedly completed: {result:?}"),
            signaled = notify_rx => signaled,
        }
    });
    match entered {
        Ok(true) => {}
        _ => panic!("the gated initial render never reached the model call"),
    }

    drop(start);
    gate.open();
    let _joined = signal_thread.join();

    let clean = expect_ok(block_on(handle.start_app(
        package(
            "lua.ui.dropped-start.clean",
            r#"
            freya.ui.view("clean.main", { slot = "main" }, function()
                return { type = "text", key = "root", text = "clean" }
            end)
            "#,
        ),
        Vec::new(),
    )));
    let snapshot = expect_ok(handle.ui_snapshot(&clean));
    assert_eq!(snapshot.revision(), 1);
    assert_eq!(snapshot.views().len(), 1);
    assert_eq!(
        view_texts(snapshot.views()[0].tree()),
        vec!["clean".to_owned()]
    );
    expect_ok(block_on(handle.stop_app(&clean)));
}

const PENDING_ACTION_APP: &str = r#"
local finished = 0
freya.ui.view("slow.action", { slot = "main" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "done", text = "done " .. finished },
            { type = "button", key = "slow", label = "Slow", action = "slow" }
        }
    }
end)
freya.ui.action("slow.action", "slow", function()
    local reply = freya.llm.generate({ prompt = "hold", model = "scripted/model" })
    finished = finished + 1
    return { text = reply.text }
end)
"#;

const SLOW_RENDER_APP: &str = r#"
local mode = "initial"
freya.ui.view("slow.main", { slot = "main" }, function()
    if mode == "slow" then
        local reply = freya.llm.generate({ prompt = "hold", model = "scripted/model" })
        return { type = "text", key = "root", text = "late " .. reply.text }
    end
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "mode", text = "mode " .. mode },
            { type = "button", key = "slow", label = "Slow", action = "slow" }
        }
    }
end)
freya.ui.action("slow.main", "slow", function()
    mode = "slow"
    return { mode = mode }
end)
"#;

const APP_SIBLING_SOURCE: &str = r#"
local count = 0
freya.ui.view("app.main", { slot = "main" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "count", text = "app " .. count },
            { type = "button", key = "ok", label = "Ok", action = "ok" }
        }
    }
end)
freya.ui.action("app.main", "ok", function()
    count = count + 1
    return { count = count }
end)
"#;

const FAILING_PLUGIN_SOURCE: &str = r#"
local mode = "good"
freya.ui.view("panel.main", { slot = "panel" }, function()
    if mode == "spin" then
        while true do end
    end
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "mode", text = "panel " .. mode },
            { type = "button", key = "spin", label = "Spin", action = "spin" }
        }
    }
end)
freya.ui.action("panel.main", "spin", function()
    mode = "spin"
    return { mode = mode }
end)
"#;

fn gated_runtime() -> (Runtime, ScriptedGate, mpsc::Receiver<()>) {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = mpsc::channel();
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "late"))
        .with_gate(gate.clone())
        .with_entry_signal(entered_tx);
    (
        Runtime::new(Provider::new(Arc::new(generator))),
        gate,
        entered_rx,
    )
}

fn wait_entered(entered: &mpsc::Receiver<()>, context: &str) {
    match entered.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("{context}: {error}"),
    }
}

fn poll_pending<F: Future>(future: &mut Pin<Box<F>>, context: &str) {
    let waker = Waker::noop();
    let mut task_context = Context::from_waker(waker);
    match future.as_mut().poll(&mut task_context) {
        Poll::Pending => {}
        Poll::Ready(_) => panic!("{context}: expected the future to wait"),
    }
}

#[test]
fn stopping_an_app_removes_saved_runtime_views_and_actions_and_wakes_waiters() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.stop-runtime", VIEW_APP), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 1);
    let token = first_action(initial.views()[0].tree());
    let saved = runtime
        .app_runtime(&instance)
        .unwrap_or_else(|| panic!("the Lua package runtime was not exposed"));
    assert_eq!(saved.view_ids(), vec!["chat.main".to_owned()]);
    assert_eq!(saved.action_names("chat.main"), vec!["send".to_owned()]);

    let mut waiter = Box::pin(runtime.wait_ui_snapshot(&instance, initial.revision()));
    poll_pending(&mut waiter, "snapshot waiter before stop");

    let report = expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(report.scope_closed());
    match block_on(waiter) {
        Ok(snapshot) => panic!(
            "a stopped instance delivered snapshot revision {}",
            snapshot.revision()
        ),
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::InstanceStopped),
    }

    assert!(runtime.app_runtime(&instance).is_none());
    assert!(!saved.is_active());
    assert!(saved.view_ids().is_empty());
    assert!(saved.view_registration("chat.main").is_none());
    assert!(saved.action_names("chat.main").is_empty());
    let view_error = expect_err(block_on(saved.render_view(
        "chat.main",
        HostValue::Null,
        &freya_runtime::CallContext::new(),
    )));
    assert_eq!(
        view_error.code(),
        freya_runtime::LuaHostErrorCode::RealmClosed
    );
    let action_error = expect_err(block_on(saved.invoke_ui_action(
        "chat.main",
        "send",
        HostValue::Null,
        &freya_runtime::CallContext::new(),
    )));
    assert_eq!(
        action_error.code(),
        freya_runtime::LuaHostErrorCode::RealmClosed
    );
    assert_eq!(
        expect_err(runtime.ui_snapshot(&instance)).code(),
        RuntimeErrorCode::InstanceNotFound
    );
    expect_code(
        dispatch_null(&runtime, token),
        RuntimeErrorCode::UiActionRejected,
        "token after stop_app",
    );
}

#[test]
fn stopping_an_app_during_a_pending_action_returns_instance_stopped() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = expect_ok(block_on(runtime.start_app(
        package("lua.ui.pending-action", PENDING_ACTION_APP),
        Vec::new(),
    )));
    let initial = snapshot(&runtime, &instance);
    let token = first_action(initial.views()[0].tree());
    let handle = runtime.handle();

    let (dispatch_tx, dispatch_rx) = mpsc::channel();
    let dispatch_handle = handle.clone();
    let dispatch_thread = std::thread::spawn(move || {
        let result = block_on(
            dispatch_handle.dispatch_ui_action(UiActionRequest::new(token, HostValue::Null)),
        );
        let _sent = dispatch_tx.send(result);
    });
    wait_entered(&entered, "the pending action never reached the model call");

    let mut waiter = Box::pin(handle.wait_ui_snapshot(&instance, initial.revision()));
    poll_pending(
        &mut waiter,
        "snapshot waiter before stopping a pending action",
    );

    let (stop_tx, stop_rx) = mpsc::channel();
    let stop_handle = handle.clone();
    let stop_instance = instance.clone();
    let stop_thread = std::thread::spawn(move || {
        let result = block_on(stop_handle.stop_app(&stop_instance));
        let _sent = stop_tx.send(result);
    });

    match block_on(waiter) {
        Ok(snapshot) => panic!(
            "a stopping instance delivered snapshot revision {}",
            snapshot.revision()
        ),
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::InstanceStopped),
    }
    gate.open();

    let stop_result = match stop_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(result) => result,
        Err(error) => panic!("stop_app did not finish after the gate opened: {error}"),
    };
    let report = expect_ok(stop_result);
    assert!(report.scope_closed());
    let dispatch_result = match dispatch_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(result) => result,
        Err(error) => panic!("the pending action did not finish after the gate opened: {error}"),
    };
    let error = expect_err(dispatch_result);
    assert_eq!(
        error.code(),
        RuntimeErrorCode::InstanceStopped,
        "a stopped instance must report InstanceStopped instead of a callback failure"
    );
    let _joined = dispatch_thread.join();
    let _joined = stop_thread.join();
    assert_eq!(
        expect_err(handle.ui_snapshot(&instance)).code(),
        RuntimeErrorCode::InstanceNotFound
    );
    expect_code(
        dispatch_null(&handle, token),
        RuntimeErrorCode::UiActionRejected,
        "token of a stopped pending action",
    );
}

#[test]
fn stopping_an_app_during_a_slow_render_discards_the_late_result() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.slow-render", SLOW_RENDER_APP), Vec::new()),
    ));
    let initial = snapshot(&runtime, &instance);
    let token = first_action(initial.views()[0].tree());
    let handle = runtime.handle();

    let (dispatch_tx, dispatch_rx) = mpsc::channel();
    let dispatch_handle = handle.clone();
    let dispatch_thread = std::thread::spawn(move || {
        let result = block_on(
            dispatch_handle.dispatch_ui_action(UiActionRequest::new(token, HostValue::Null)),
        );
        let _sent = dispatch_tx.send(result);
    });
    wait_entered(
        &entered,
        "the slow view render never reached the model call",
    );

    let mut waiter = Box::pin(handle.wait_ui_snapshot(&instance, initial.revision()));
    poll_pending(&mut waiter, "snapshot waiter before stopping a slow render");

    let (stop_tx, stop_rx) = mpsc::channel();
    let stop_handle = handle.clone();
    let stop_instance = instance.clone();
    let stop_thread = std::thread::spawn(move || {
        let result = block_on(stop_handle.stop_app(&stop_instance));
        let _sent = stop_tx.send(result);
    });

    match block_on(waiter) {
        Ok(snapshot) => panic!(
            "a stopping instance delivered snapshot revision {}",
            snapshot.revision()
        ),
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::InstanceStopped),
    }
    gate.open();

    let stop_result = match stop_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(result) => result,
        Err(error) => panic!("stop_app did not finish after the slow render released: {error}"),
    };
    let report = expect_ok(stop_result);
    assert!(report.scope_closed());
    let dispatch_result = match dispatch_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(result) => result,
        Err(error) => {
            panic!("the slow render action did not finish after the gate opened: {error}")
        }
    };
    let error = expect_err(dispatch_result);
    assert_eq!(error.code(), RuntimeErrorCode::InstanceStopped);
    let _joined = dispatch_thread.join();
    let _joined = stop_thread.join();
    assert_eq!(
        expect_err(handle.ui_snapshot(&instance)).code(),
        RuntimeErrorCode::InstanceNotFound
    );
    expect_code(
        dispatch_null(&handle, token),
        RuntimeErrorCode::UiActionRejected,
        "token of an instance stopped during a slow render",
    );
}

#[test]
fn a_failed_plugin_realm_keeps_the_app_view_authority_and_stop_succeeds() {
    let runtime = limited_runtime();
    let instance = expect_ok(block_on(runtime.start_app(
        package("lua.ui.plugin-sibling.app", APP_SIBLING_SOURCE),
        vec![package(
            "lua.ui.plugin-sibling.plugin",
            FAILING_PLUGIN_SOURCE,
        )],
    )));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 2);
    assert_eq!(initial.views().len(), 2);
    let app_token = labelled_action(initial.views()[0].tree(), "Ok");
    let plugin_spin = labelled_action(initial.views()[1].tree(), "Spin");

    expect_ok(dispatch_null(&runtime, plugin_spin));
    assert_eq!(
        snapshot(&runtime, &instance),
        initial,
        "a failed plugin render keeps the last committed snapshot"
    );

    expect_ok(dispatch_null(&runtime, app_token));
    let after = snapshot(&runtime, &instance);
    assert_eq!(after.revision(), 3);
    assert_eq!(
        view_texts(after.views()[0].tree()),
        vec!["app 1".to_owned(), "button:Ok".to_owned()]
    );
    assert_eq!(
        view_texts(after.views()[1].tree()),
        vec!["panel good".to_owned(), "button:Spin".to_owned()]
    );

    let report = expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(report.scope_closed());
}

const REJECT_INVALIDATE_APP: &str = r#"
freya.app.command("missing", function()
    freya.ui.invalidate("missing.view")
    return { ok = true }
end)
freya.ui.view("reject.main", { slot = "main" }, function()
    return { type = "text", key = "root", text = "app" }
end)
"#;

const REJECT_INVALIDATE_PLUGIN: &str = r#"
freya.context.register_service("reject.foreign.service", function()
    freya.ui.invalidate("reject.main")
    return { ok = true }
end)
freya.ui.view("reject.panel", { slot = "panel" }, function()
    return { type = "text", key = "root", text = "plugin" }
end)
"#;

#[test]
fn invalidation_rejects_unknown_views_and_foreign_plugin_ownership() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(runtime.start_app(
        package("lua.ui.staging.reject-app", REJECT_INVALIDATE_APP),
        vec![package(
            "lua.ui.staging.reject-plugin",
            REJECT_INVALIDATE_PLUGIN,
        )
        .provide("reject.foreign.service")],
    )));
    let initial = snapshot(&runtime, &instance);
    assert_eq!(initial.revision(), 2);
    assert_eq!(initial.views().len(), 2);

    let missing = expect_err(block_on(runtime.run(&instance, "missing", HostValue::Null)));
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
        "reject.foreign.service",
        HostValue::Null,
    )));
    assert_eq!(foreign.code(), RuntimeErrorCode::LuaFailed);
    assert!(
        foreign.message().contains("UI_VIEW_NOT_FOUND"),
        "the foreign ownership rejection code was lost: {}",
        foreign.message()
    );
    assert!(
        foreign.message().contains("reject.main"),
        "the rejected foreign view id was lost: {}",
        foreign.message()
    );
    assert_eq!(
        snapshot(&runtime, &instance),
        initial,
        "rejected invalidations must not publish a revision"
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}
