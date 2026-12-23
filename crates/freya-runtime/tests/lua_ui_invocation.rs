//! Runtime staging and invocation of Lua UI view and action callbacks.

mod common;
mod support;

use std::future::Future;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use freya_kernel::{Kernel, PluginFactory, ScopeVisibility};
use freya_lua_host::LuaHost;
use freya_runtime::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue,
    LuaHostError, LuaHostErrorCode, LuaPackage, LuaPackageRuntime, LuaPluginFactory,
    LuaViewRegistration, PackageSource, ValueLimits,
};

use common::{block_on, expect_ok};
use support::{expect_err, test_dispatcher};

const UI_SOURCE: &str = r#"
freya.ui.view("chat.main", { slot = "main", title = "Chat" }, function(arguments)
    return {
        kind = "column",
        children = {
            { kind = "text", key = "greeting", text = "hello " .. arguments.name }
        }
    }
end)
freya.ui.view("chat.status", { slot = "status" }, function()
    return { kind = "text", key = "status", text = "ready" }
end)
freya.ui.action("chat.main", "send", function(arguments)
    return { sent = arguments.text, count = 1 }
end)
"#;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn host() -> LuaHost {
    LuaHost::new(test_dispatcher())
}

fn package(source: &str) -> LuaPackage {
    LuaPackage::new("lua.ui.invocation", "1.0.0")
        .with_source(PackageSource::inline(source, "@lua.ui.invocation/init.lua"))
}

fn mount_runtime(factory: &Arc<LuaPluginFactory>) -> Arc<LuaPackageRuntime> {
    match factory.package_runtime() {
        Some(runtime) => runtime,
        None => panic!("the factory did not expose its active runtime"),
    }
}

#[test]
fn a_mounted_lua_package_renders_views_and_invokes_actions() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let factory = Arc::new(LuaPluginFactory::new(Arc::new(host()), package(UI_SOURCE)));
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    let runtime = mount_runtime(&factory);

    assert_eq!(
        runtime.view_ids(),
        vec!["chat.main".to_owned(), "chat.status".to_owned()]
    );
    let view: LuaViewRegistration = match runtime.view_registration("chat.main") {
        Some(view) => view,
        None => panic!("the runtime did not expose its staged view metadata"),
    };
    assert_eq!(view.id, "chat.main");
    assert_eq!(view.slot, "main");
    assert_eq!(view.title.as_deref(), Some("Chat"));
    assert!(runtime.view_registration("chat.missing").is_none());
    assert_eq!(runtime.action_names("chat.main"), vec!["send".to_owned()]);
    assert!(runtime.action_names("chat.missing").is_empty());

    let arguments = HostValue::map([("name".to_owned(), HostValue::String("Freya".to_owned()))]);
    let rendered = expect_ok(block_on(runtime.render_view(
        "chat.main",
        arguments,
        &CallContext::new(),
    )));
    assert_eq!(
        rendered.get("kind"),
        Some(&HostValue::String("column".to_owned()))
    );
    let children = match rendered.get("children").and_then(HostValue::as_array) {
        Some(children) => children,
        None => panic!("the view did not return a children array"),
    };
    assert_eq!(children.len(), 1);
    assert_eq!(
        children[0].get("text"),
        Some(&HostValue::String("hello Freya".to_owned()))
    );

    let arguments = HostValue::map([("text".to_owned(), HostValue::String("hi".to_owned()))]);
    let result = expect_ok(block_on(runtime.invoke_ui_action(
        "chat.main",
        "send",
        arguments,
        &CallContext::new(),
    )));
    assert_eq!(
        result.get("sent"),
        Some(&HostValue::String("hi".to_owned()))
    );
    assert_eq!(result.get("count").and_then(HostValue::as_i64), Some(1));

    let view_error = expect_err(block_on(runtime.render_view(
        "chat.missing",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(view_error.code(), LuaHostErrorCode::UiViewNotFound);
    assert_eq!(view_error.code().as_str(), "UI_VIEW_NOT_FOUND");

    let action_view_error = expect_err(block_on(runtime.invoke_ui_action(
        "chat.missing",
        "send",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(action_view_error.code(), LuaHostErrorCode::UiViewNotFound);

    let action_error = expect_err(block_on(runtime.invoke_ui_action(
        "chat.main",
        "missing",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(action_error.code(), LuaHostErrorCode::UiActionNotFound);
    assert_eq!(action_error.code().as_str(), "UI_ACTION_NOT_FOUND");
}

#[test]
fn ui_action_arguments_outside_realm_value_limits_are_rejected_before_lua_runs() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let factory = Arc::new(LuaPluginFactory::new(Arc::new(host()), package(UI_SOURCE)));
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    let runtime = mount_runtime(&factory);

    let limits = ValueLimits::default();
    let mut deep = HostValue::Null;
    for _ in 0..=limits.max_depth {
        deep = HostValue::Array(vec![deep]);
    }
    let error = expect_err(block_on(runtime.invoke_ui_action(
        "chat.main",
        "send",
        deep,
        &CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);

    let oversized = HostValue::map([(
        "text".to_owned(),
        HostValue::String("x".repeat(limits.max_string_bytes + 1)),
    )]);
    let error = expect_err(block_on(runtime.invoke_ui_action(
        "chat.main",
        "send",
        oversized,
        &CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);

    let result = expect_ok(block_on(runtime.invoke_ui_action(
        "chat.main",
        "send",
        HostValue::map([("text".to_owned(), HostValue::String("hi".to_owned()))]),
        &CallContext::new(),
    )));
    assert_eq!(
        result.get("sent"),
        Some(&HostValue::String("hi".to_owned()))
    );
}

#[test]
fn lua_errors_and_invalid_returns_from_ui_callbacks_map_to_ui_failed_codes() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let factory = Arc::new(LuaPluginFactory::new(
        Arc::new(host()),
        package(
            r#"
            freya.ui.view("chat.broken", { slot = "main" }, function()
                error("view exploded")
            end)
            freya.ui.view("chat.invalid", { slot = "main" }, function()
                return function() end
            end)
            freya.ui.view("chat.cycle", { slot = "main" }, function()
                local value = {}
                value.self = value
                return value
            end)
            freya.ui.view("chat.ok", { slot = "main" }, function()
                return { ok = true }
            end)
            freya.ui.action("chat.invalid", "explode", function()
                error("action exploded")
            end)
            freya.ui.action("chat.invalid", "cycle", function()
                local value = {}
                value.self = value
                return value
            end)
            "#,
        ),
    ));
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    let runtime = mount_runtime(&factory);

    let error = expect_err(block_on(runtime.render_view(
        "chat.broken",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::UiViewFailed);
    assert_eq!(error.code().as_str(), "UI_VIEW_FAILED");
    assert!(
        error.message().contains("view exploded"),
        "the Lua error text was lost: {}",
        error.message()
    );

    let invalid = expect_err(block_on(runtime.render_view(
        "chat.invalid",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(invalid.code(), LuaHostErrorCode::UiViewFailed);

    let cycle = expect_err(block_on(runtime.render_view(
        "chat.cycle",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(cycle.code(), LuaHostErrorCode::UiViewFailed);
    assert!(
        cycle.message().contains("cycle"),
        "the invalid return reason was lost: {}",
        cycle.message()
    );

    let action_error = expect_err(block_on(runtime.invoke_ui_action(
        "chat.invalid",
        "explode",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(action_error.code(), LuaHostErrorCode::UiActionFailed);
    assert_eq!(action_error.code().as_str(), "UI_ACTION_FAILED");
    assert!(
        action_error.message().contains("action exploded"),
        "the Lua error text was lost: {}",
        action_error.message()
    );

    let action_cycle = expect_err(block_on(runtime.invoke_ui_action(
        "chat.invalid",
        "cycle",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(action_cycle.code(), LuaHostErrorCode::UiActionFailed);

    let rendered = expect_ok(block_on(runtime.render_view(
        "chat.ok",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(rendered.get("ok"), Some(&HostValue::Bool(true)));
}

#[test]
fn unloading_a_package_rejects_ui_invocation_with_realm_closed() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let factory = Arc::new(LuaPluginFactory::new(Arc::new(host()), package(UI_SOURCE)));
    let mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    let runtime = mount_runtime(&factory);
    assert!(runtime.is_active());

    let _unloaded = expect_ok(block_on(kernel.unload_in(scope.id(), mounted.plugin())));
    assert!(!runtime.is_active());
    assert!(runtime.view_ids().is_empty());
    assert!(runtime.view_registration("chat.main").is_none());
    assert!(runtime.action_names("chat.main").is_empty());

    let view_error = expect_err(block_on(runtime.render_view(
        "chat.main",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(view_error.code(), LuaHostErrorCode::RealmClosed);
    let action_error = expect_err(block_on(runtime.invoke_ui_action(
        "chat.main",
        "send",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(action_error.code(), LuaHostErrorCode::RealmClosed);
}

#[test]
fn a_cancelled_ui_invocation_is_rejected_before_touching_the_realm() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let factory = Arc::new(LuaPluginFactory::new(Arc::new(host()), package(UI_SOURCE)));
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    let runtime = mount_runtime(&factory);
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let context = CallContext::new().with_cancellation(cancellation);

    let view_error = expect_err(block_on(runtime.render_view(
        "chat.main",
        HostValue::Null,
        &context,
    )));
    assert_eq!(view_error.code(), LuaHostErrorCode::Cancelled);
    let action_error = expect_err(block_on(runtime.invoke_ui_action(
        "chat.main",
        "send",
        HostValue::Null,
        &context,
    )));
    assert_eq!(action_error.code(), LuaHostErrorCode::Cancelled);

    let rendered = expect_ok(block_on(runtime.render_view(
        "chat.main",
        HostValue::map([("name".to_owned(), HostValue::String("Freya".to_owned()))]),
        &CallContext::new(),
    )));
    assert_eq!(
        rendered.get("kind"),
        Some(&HostValue::String("column".to_owned()))
    );
}

#[test]
fn a_failed_load_does_not_publish_staged_views_or_actions() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let factory = Arc::new(LuaPluginFactory::new(
        Arc::new(host()),
        package(
            r#"
            freya.ui.view("chat.staged", { slot = "main" }, function()
                return { text = "never" }
            end)
            freya.ui.action("chat.staged", "send", function()
                return { sent = true }
            end)
            error("the activation fails after staging UI")
            "#,
        ),
    ));
    let error = expect_err(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    assert!(!error.to_string().is_empty());
    assert!(
        factory.package_runtime().is_none(),
        "a failed load must not publish a runtime with staged views or actions"
    );
}

#[test]
fn a_failed_activation_drops_the_staged_runtime_and_its_ui_metadata() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let factory = Arc::new(LuaPluginFactory::new(
        Arc::new(host()),
        package(
            r#"
            freya.ui.view("chat.staged", { slot = "main" }, function()
                return { text = "never" }
            end)
            freya.ui.action("chat.staged", "send", function()
                return { sent = true }
            end)
            freya.context.register_service("undeclared.service", function()
                return { ok = true }
            end)
            "#,
        ),
    ));
    let error = expect_err(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    assert!(!error.to_string().is_empty());
    assert!(
        factory.package_runtime().is_none(),
        "a failed activation must drop its staged runtime and UI registrations"
    );
}

/// A dispatcher whose model call signals that it was reached and then holds the
/// realm until the test opens the gate.
struct GatedDispatcher {
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    open: Arc<(Mutex<bool>, Condvar)>,
}

impl HostDispatcher for GatedDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        if let Some(sender) = lock(&self.entered).take() {
            let _sent = sender.send(());
        }
        let mut open = lock(&self.open.0);
        while !*open {
            open = match self.open.1.wait(open) {
                Ok(open) => open,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        Ok(HostLlmResponse {
            text: "held".to_owned(),
            model: "scripted/model".to_owned(),
            finish: "stop".to_owned(),
            tool_calls: Vec::new(),
        })
    }

    fn invoke_tool(
        &self,
        _name: &str,
        _arguments: &HostValue,
        _context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this test dispatcher has no tool registry",
        ))
    }
}

#[test]
fn a_staged_ui_runtime_is_not_usable_until_the_activation_commits() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let (entered, wait) = std::sync::mpsc::channel();
    let open = Arc::new((Mutex::new(false), Condvar::new()));
    let host = LuaHost::new(Arc::new(GatedDispatcher {
        entered: Mutex::new(Some(entered)),
        open: Arc::clone(&open),
    }));
    let factory = Arc::new(LuaPluginFactory::new(
        Arc::new(host),
        package(
            r#"
            freya.ui.view("chat.staged", { slot = "main" }, function()
                return { text = "staged view" }
            end)
            freya.ui.action("chat.staged", "send", function()
                return { sent = true }
            end)
            freya.llm.generate({ prompt = "hold the load open" })
            "#,
        ),
    ));

    let mut mount =
        Box::pin(kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>));
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    assert!(
        matches!(mount.as_mut().poll(&mut context), Poll::Pending),
        "the load must still be running"
    );
    match wait.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the package entry never reached the model call: {error}"),
    }
    assert!(
        factory.package_runtime().is_none(),
        "a loading activation must not publish its staged UI registrations"
    );

    {
        let mut state = lock(&open.0);
        *state = true;
        open.1.notify_all();
    }
    let _mounted = expect_ok(block_on(mount));
    let runtime = mount_runtime(&factory);
    assert_eq!(runtime.view_ids(), vec!["chat.staged".to_owned()]);
    assert_eq!(runtime.action_names("chat.staged"), vec!["send".to_owned()]);
    let rendered = expect_ok(block_on(runtime.render_view(
        "chat.staged",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(
        rendered.get("text"),
        Some(&HostValue::String("staged view".to_owned()))
    );
}
