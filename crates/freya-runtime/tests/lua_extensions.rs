//! End-to-end Lua extension tests for prompt sections, backend hooks and
//! scoped live events.

mod common;
mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use freya_kernel::{Kernel, PluginFactory, PluginId, ScopeVisibility};
use freya_lua_host::{HostValue, LuaHostErrorCode};
use freya_runtime::{
    BackendHookMode, BackendHookRequest, CallContext, Cancellation, LuaPackage, LuaPackageRuntime,
    LuaPluginFactory, PackageSource, PromptSectionRequest, Runtime, RuntimeErrorCode,
    MAX_PROMPT_SECTION_BYTES,
};

use common::{block_on, expect_ok};
use support::{expect_err, test_dispatcher};

fn read_command(
    runtime: &Arc<LuaPackageRuntime>,
    context: &CallContext,
    command: &str,
) -> HostValue {
    expect_ok(block_on(runtime.invoke_command(
        command,
        HostValue::Null,
        context,
    )))
}

fn wait_for_non_null(runtime: &Arc<LuaPackageRuntime>, context: &CallContext) -> HostValue {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let value = read_command(runtime, context, "read");
        if value != HostValue::Null {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "the async command result did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

const PROMPT_APP: &str = r#"
freya.prompt.register({ id = "app.zeta", priority = 10 }, function(context)
    return context.marker .. ":zeta"
end)
freya.prompt.register({ id = "app.alpha", priority = -5 }, function(context)
    return context.marker .. ":alpha"
end)
"#;

const PROMPT_PLUGIN: &str = r#"
freya.prompt.register({ id = "plugin.middle" }, function(context)
    return context.marker .. ":middle"
end)
"#;

#[test]
fn prompt_sections_are_collected_in_deterministic_order_and_isolated_per_instance() {
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("ext.prompt.app", "1.0.0").with_source(PackageSource::inline(
        PROMPT_APP,
        "@ext.prompt.app/init.lua",
    ));
    let plugin = LuaPackage::new("ext.prompt.plugin", "1.0.0").with_source(PackageSource::inline(
        PROMPT_PLUGIN,
        "@ext.prompt.plugin/init.lua",
    ));
    let first = expect_ok(block_on(
        runtime.start_app(app.clone(), vec![plugin.clone()]),
    ));
    let second = expect_ok(block_on(runtime.start_app(app, vec![plugin])));

    let request = || {
        PromptSectionRequest::new(HostValue::map([(
            "marker".to_owned(),
            HostValue::String("one".to_owned()),
        )]))
    };
    let collection = expect_ok(block_on(runtime.collect_prompt_sections(&first, request())));
    let sections = collection.sections();
    assert_eq!(sections.len(), 3);
    assert_eq!(sections[0].id(), "app.alpha");
    assert_eq!(sections[0].priority(), -5);
    assert_eq!(sections[0].plugin_id().as_str(), "ext.prompt.app");
    assert_eq!(sections[0].text(), "one:alpha");
    assert_eq!(sections[1].id(), "plugin.middle");
    assert_eq!(sections[1].priority(), 0);
    assert_eq!(sections[1].plugin_id().as_str(), "ext.prompt.plugin");
    assert_eq!(sections[1].text(), "one:middle");
    assert_eq!(sections[2].id(), "app.zeta");
    assert_eq!(sections[2].priority(), 10);
    assert_eq!(sections[2].text(), "one:zeta");
    assert_eq!(
        collection.total_bytes(),
        "one:alpha".len() + "one:middle".len() + "one:zeta".len()
    );

    let other = expect_ok(block_on(runtime.collect_prompt_sections(
        &second,
        PromptSectionRequest::new(HostValue::map([(
            "marker".to_owned(),
            HostValue::String("two".to_owned()),
        )])),
    )));
    assert_eq!(other.sections()[0].text(), "two:alpha");
    assert_ne!(sections[0].generation(), other.sections()[0].generation());
}

#[test]
fn prompt_section_failures_and_limits_fail_closed() {
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("ext.prompt.invalid", "1.0.0").with_source(PackageSource::inline(
        r#"
        freya.prompt.register({ id = "a-bad" }, function()
            return { bad = true }
        end)
        freya.prompt.register({ id = "b-huge" }, function()
            return string.rep("x", 9000)
        end)
        freya.prompt.register({ id = "c-throws" }, function()
            error("broken section")
        end)
        "#,
        "@ext.prompt.invalid/init.lua",
    ));
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));

    // All sections are active; the first malformed contribution aborts closure.
    let error = expect_err(block_on(runtime.collect_prompt_sections(
        &instance,
        PromptSectionRequest::new(HostValue::Null),
    )));
    assert_eq!(error.code(), RuntimeErrorCode::ExtensionRejected);
    assert!(error.to_string().contains("must return a string"));

    // A cancelled request fails before invoking any callback.
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let error = expect_err(block_on(runtime.collect_prompt_sections(
        &instance,
        PromptSectionRequest::new(HostValue::Null).with_cancellation(cancellation),
    )));
    assert_eq!(error.code(), RuntimeErrorCode::Cancelled);

    // A context value outside the runtime value limits is rejected.
    let mut deep = HostValue::Null;
    for _ in 0..20 {
        deep = HostValue::array([deep]);
    }
    let error = expect_err(block_on(
        runtime.collect_prompt_sections(&instance, PromptSectionRequest::new(deep)),
    ));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
}

#[test]
fn prompt_collection_count_limit_is_enforced_before_callbacks_run() {
    let runtime = Runtime::without_provider();
    let mut source = String::new();
    for index in 0..=64 {
        source.push_str(&format!(
            "freya.prompt.register({{ id = \"section.{index}\" }}, function() return \"x\" end)\n"
        ));
    }
    let app = LuaPackage::new("ext.prompt.count", "1.0.0")
        .with_source(PackageSource::inline(source, "@ext.prompt.count/init.lua"));
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let error = expect_err(block_on(runtime.collect_prompt_sections(
        &instance,
        PromptSectionRequest::new(HostValue::Null),
    )));
    assert_eq!(error.code(), RuntimeErrorCode::ExtensionRejected);
    assert!(error.to_string().contains("prompt sections"));
}

const HOOK_PLUGIN_LOW: &str = r#"
freya.hooks.register({ name = "compose", mode = "transform", priority = -10 }, function(event)
    return event.payload .. ":low"
end)
freya.hooks.register({ name = "observe", mode = "observe", priority = -10 }, function(event)
    error("observe-low:" .. event.plugin)
end)
freya.hooks.register({ name = "stop", mode = "intercept", priority = -10 }, function(event)
    return { stop = true, payload = event.payload .. ":stop" }
end)
freya.hooks.register({ name = "malformed", mode = "intercept" }, function()
    return { stop = true, extra = 1 }
end)
"#;

const HOOK_PLUGIN_HIGH: &str = r#"
freya.hooks.register({ name = "compose", mode = "transform", priority = 10 }, function(event)
    return event.payload .. ":high"
end)
freya.hooks.register({ name = "observe", mode = "observe", priority = 10 }, function(event)
    error("observe-high:" .. event.plugin)
end)
freya.hooks.register({ name = "stop", mode = "intercept", priority = 10 }, function()
    error("the stopped chain must not invoke later handlers")
end)
"#;

#[test]
fn backend_hooks_observe_transform_intercept_in_deterministic_order() {
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("ext.hooks.app", "1.0.0").with_source(PackageSource::inline(
        HOOK_PLUGIN_LOW,
        "@ext.hooks.app/init.lua",
    ));
    let plugin = LuaPackage::new("ext.hooks.plugin", "1.0.0").with_source(PackageSource::inline(
        HOOK_PLUGIN_HIGH,
        "@ext.hooks.plugin/init.lua",
    ));
    let instance = expect_ok(block_on(runtime.start_app(app, vec![plugin])));

    // Observe failures are collected in deterministic priority then plugin order.
    let report = expect_ok(block_on(runtime.invoke_backend_hook(
        &instance,
        BackendHookRequest::new("observe", BackendHookMode::Observe, HostValue::Null),
    )));
    assert_eq!(report.invoked(), 0);
    assert_eq!(report.failures().len(), 2);
    assert!(report.failures()[0]
        .to_string()
        .contains("observe-low:ext.hooks.app"));
    assert!(report.failures()[1]
        .to_string()
        .contains("observe-high:ext.hooks.plugin"));

    // Transform handlers run in ascending priority order and compose payloads.
    let report = expect_ok(block_on(runtime.invoke_backend_hook(
        &instance,
        BackendHookRequest::new(
            "compose",
            BackendHookMode::Transform,
            HostValue::String("start".to_owned()),
        ),
    )));
    assert_eq!(report.invoked(), 2);
    assert_eq!(
        report.payload(),
        &HostValue::String("start:low:high".to_owned())
    );

    // The first intercept handler stops the chain; the later handler never runs.
    let report = expect_ok(block_on(runtime.invoke_backend_hook(
        &instance,
        BackendHookRequest::new(
            "stop",
            BackendHookMode::Intercept,
            HostValue::String("base".to_owned()),
        ),
    )));
    assert_eq!(report.invoked(), 1);
    assert!(report.stopped());
    assert_eq!(report.payload(), &HostValue::String("base:stop".to_owned()));

    // A malformed decision table is rejected structurally.
    let error = expect_err(block_on(runtime.invoke_backend_hook(
        &instance,
        BackendHookRequest::new("malformed", BackendHookMode::Intercept, HostValue::Null),
    )));
    assert_eq!(error.code(), RuntimeErrorCode::ExtensionRejected);
    assert!(error
        .to_string()
        .contains("unknown intercept hook decision field"));

    // Invalid request names, payloads and cancelled requests fail closed.
    let error = expect_err(block_on(runtime.invoke_backend_hook(
        &instance,
        BackendHookRequest::new("", BackendHookMode::Observe, HostValue::Null),
    )));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    let oversized = HostValue::String("x".repeat(70 * 1024));
    let error = expect_err(block_on(runtime.invoke_backend_hook(
        &instance,
        BackendHookRequest::new("observe", BackendHookMode::Observe, oversized),
    )));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let error = expect_err(block_on(
        runtime.invoke_backend_hook(
            &instance,
            BackendHookRequest::new("observe", BackendHookMode::Observe, HostValue::Null)
                .with_cancellation(cancellation),
        ),
    ));
    assert_eq!(error.code(), RuntimeErrorCode::Cancelled);
}

#[test]
fn stopping_an_instance_revokes_prompt_hooks_and_scoped_events() {
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("ext.lifecycle", "1.0.0").with_source(PackageSource::inline(
        r#"
        freya.prompt.register({ id = "life.section" }, function() return "text" end)
        freya.hooks.register({ name = "life", mode = "observe" }, function() end)
        freya.events.on("life.event", function() end)
        freya.app.command("noop", function() return true end)
        "#,
        "@ext.lifecycle/init.lua",
    ));
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let app_runtime = match runtime.app_runtime(&instance) {
        Some(app_runtime) => app_runtime,
        None => panic!("the app runtime must be active before stop"),
    };
    assert!(app_runtime.is_active());
    assert!(!app_runtime.prompt_section_registrations().is_empty());
    assert!(!app_runtime
        .backend_hook_registrations("life", freya_lua_host::LuaBackendHookMode::Observe)
        .is_empty());

    let _stopped = expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(!app_runtime.is_active());
    assert!(app_runtime.prompt_section_registrations().is_empty());
    assert!(app_runtime
        .backend_hook_registrations("life", freya_lua_host::LuaBackendHookMode::Observe)
        .is_empty());
    let stale = expect_err(block_on(app_runtime.invoke_command(
        "noop",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(stale.code(), LuaHostErrorCode::RealmClosed);

    let error = expect_err(block_on(runtime.collect_prompt_sections(
        &instance,
        PromptSectionRequest::new(HostValue::Null),
    )));
    assert!(matches!(
        error.code(),
        RuntimeErrorCode::InstanceNotFound | RuntimeErrorCode::InstanceStopped
    ));
    let error = expect_err(block_on(runtime.invoke_backend_hook(
        &instance,
        BackendHookRequest::new("life", BackendHookMode::Observe, HostValue::Null),
    )));
    assert!(matches!(
        error.code(),
        RuntimeErrorCode::InstanceNotFound | RuntimeErrorCode::InstanceStopped
    ));
    let error = expect_err(block_on(runtime.emit(
        &instance,
        "life.event",
        HostValue::Null,
    )));
    assert!(matches!(
        error.code(),
        RuntimeErrorCode::InstanceNotFound | RuntimeErrorCode::InstanceStopped
    ));
}

#[test]
fn unloaded_generations_cannot_reach_prompt_hook_or_event_callbacks() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let plugin_id = PluginId::new("ext.reload");
    let old_package = LuaPackage::new("ext.reload", "1.0.0").with_source(PackageSource::inline(
        r#"
        freya.prompt.register({ id = "old.section" }, function() return "old" end)
        freya.hooks.register({ name = "old.hook", mode = "observe" }, function() end)
        freya.app.command("old", function() return "old" end)
        "#,
        "@ext.reload/old/init.lua",
    ));
    let old_factory = Arc::new(LuaPluginFactory::new(test_host(), old_package));
    let _old_mount = expect_ok(block_on(kernel.mount_in(
        scope.id(),
        Arc::clone(&old_factory) as Arc<dyn PluginFactory>,
    )));
    let old_runtime = match old_factory.package_runtime() {
        Some(runtime) => runtime,
        None => panic!("the first generation must be active"),
    };
    assert_eq!(old_runtime.prompt_section_registrations().len(), 1);

    let new_package = LuaPackage::new("ext.reload", "2.0.0").with_source(PackageSource::inline(
        r#"
        freya.prompt.register({ id = "new.section" }, function() return "new" end)
        freya.hooks.register({ name = "new.hook", mode = "observe" }, function() end)
        "#,
        "@ext.reload/new/init.lua",
    ));
    let new_factory = Arc::new(LuaPluginFactory::new(test_host(), new_package));
    let _reloaded = expect_ok(block_on(
        kernel.reload_in(scope.id(), new_factory as Arc<dyn PluginFactory>),
    ));
    assert!(!old_runtime.is_active());
    assert!(old_runtime.prompt_section_registrations().is_empty());
    assert!(old_runtime
        .backend_hook_registrations("old.hook", freya_lua_host::LuaBackendHookMode::Observe)
        .is_empty());
    let stale = expect_err(block_on(old_runtime.invoke_command(
        "old",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(stale.code(), LuaHostErrorCode::RealmClosed);

    let _unloaded = expect_ok(block_on(kernel.unload_in(scope.id(), plugin_id)));
}

fn test_host() -> Arc<freya_lua_host::LuaHost> {
    Arc::new(freya_lua_host::LuaHost::new(test_dispatcher()))
}

const EVENT_APP: &str = r#"
last = nil
hits = 0
freya.events.on("ext.ping", function()
    hits = hits + 1
end)
freya.events.subscribe("ext.transform", { mode = "transform" }, function(event)
    return { value = event.payload.value + 1 }
end)
freya.events.subscribe("ext.intercept", { mode = "intercept" }, function(event)
    return { stop = true, payload = { value = event.payload.value * 2 } }
end)
freya.events.subscribe("ext.local", { mode = "transform", scope = "local" }, function(event)
    return { value = event.payload.value + 10 }
end)
freya.app.command("emit_transform", function()
    freya.async.spawn(function()
        last = freya.events.emit("ext.transform", { value = 5 }, { mode = "transform" })
    end)
    return true
end)
freya.app.command("emit_capture", function()
    freya.async.spawn(function()
        local ok, reply = pcall(function()
            return freya.events.emit("ext.transform", { value = 5 }, { mode = "transform" })
        end)
        if ok then
            last = reply
        else
            last = { ok = false, failure = tostring(reply) }
        end
    end)
    return true
end)
freya.app.command("emit_intercept", function()
    freya.async.spawn(function()
        last = freya.events.emit("ext.intercept", { value = 5 }, { mode = "intercept" })
    end)
    return true
end)
freya.app.command("emit_local", function()
    freya.async.spawn(function()
        last = freya.events.emit("ext.local", { value = 5 }, { mode = "transform", scope = "local" })
    end)
    return true
end)
freya.app.command("emit_cross", function()
    freya.async.spawn(function()
        last = freya.events.emit("ext.instance", { value = 5 }, { mode = "transform" })
    end)
    return true
end)
freya.app.command("emit_ping", function()
    freya.async.spawn(function()
        last = freya.events.emit("ext.ping", {})
    end)
    return true
end)
freya.app.command("hits", function()
    return hits
end)
freya.app.command("read", function()
    local value = last
    last = nil
    return value
end)
"#;

const EVENT_PLUGIN: &str = r#"
freya.events.subscribe("ext.instance", { mode = "transform" }, function(event)
    return { value = event.payload.value + 100 }
end)
"#;

#[test]
fn scoped_events_dispatch_transform_and_intercept_with_instance_and_local_scopes() {
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("ext.events.app", "1.0.0")
        .with_source(PackageSource::inline(EVENT_APP, "@ext.events.app/init.lua"));
    let plugin = LuaPackage::new("ext.events.plugin", "1.0.0").with_source(PackageSource::inline(
        EVENT_PLUGIN,
        "@ext.events.plugin/init.lua",
    ));
    let instance = expect_ok(block_on(runtime.start_app(app, vec![plugin])));
    let app_runtime = match runtime.app_runtime(&instance) {
        Some(app_runtime) => app_runtime,
        None => panic!("the app runtime must be active"),
    };
    let context = CallContext::new()
        .with_app("ext.events.app")
        .with_instance(instance.as_str())
        .with_plugin("ext.events.app");

    let _ = block_on(app_runtime.invoke_command("emit_transform", HostValue::Null, &context));
    let transformed = wait_for_non_null(&app_runtime, &context);
    assert_eq!(transformed.get("invoked"), Some(&HostValue::Integer(1)));
    assert_eq!(transformed.get("stopped"), Some(&HostValue::Bool(false)));
    let payload = match transformed.get("payload") {
        Some(payload) => payload,
        None => panic!("the transform emission result must carry a payload"),
    };
    assert_eq!(payload.get("value"), Some(&HostValue::Integer(6)));

    let _ = block_on(app_runtime.invoke_command("emit_intercept", HostValue::Null, &context));
    let intercepted = wait_for_non_null(&app_runtime, &context);
    assert_eq!(intercepted.get("invoked"), Some(&HostValue::Integer(1)));
    assert_eq!(intercepted.get("stopped"), Some(&HostValue::Bool(true)));
    let payload = match intercepted.get("payload") {
        Some(payload) => payload,
        None => panic!("the intercept emission result must carry a payload"),
    };
    assert_eq!(payload.get("value"), Some(&HostValue::Integer(10)));

    let _ = block_on(app_runtime.invoke_command("emit_local", HostValue::Null, &context));
    let local = wait_for_non_null(&app_runtime, &context);
    assert_eq!(local.get("invoked"), Some(&HostValue::Integer(1)));
    let payload = match local.get("payload") {
        Some(payload) => payload,
        None => panic!("the local emission result must carry a payload"),
    };
    assert_eq!(payload.get("value"), Some(&HostValue::Integer(15)));

    // An instance-scoped emission from the app realm reaches the private
    // plugin realm's transform handler and returns its replaced payload.
    let _ = block_on(app_runtime.invoke_command("emit_cross", HostValue::Null, &context));
    let cross = wait_for_non_null(&app_runtime, &context);
    assert_eq!(cross.get("invoked"), Some(&HostValue::Integer(1)));
    let payload = match cross.get("payload") {
        Some(payload) => payload,
        None => panic!("the cross-realm emission result must carry a payload"),
    };
    assert_eq!(payload.get("value"), Some(&HostValue::Integer(105)));
}

#[test]
fn scoped_events_reject_spoofed_instance_identity_and_stay_isolated() {
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("ext.events.iso", "1.0.0")
        .with_source(PackageSource::inline(EVENT_APP, "@ext.events.iso/init.lua"));
    let first = expect_ok(block_on(runtime.start_app(app.clone(), Vec::new())));
    let second = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let first_runtime = match runtime.app_runtime(&first) {
        Some(app_runtime) => app_runtime,
        None => panic!("the first app runtime must be active"),
    };
    let second_runtime = match runtime.app_runtime(&second) {
        Some(app_runtime) => app_runtime,
        None => panic!("the second app runtime must be active"),
    };
    let first_context = CallContext::new()
        .with_app("ext.events.iso")
        .with_instance(first.as_str())
        .with_plugin("ext.events.iso");
    let second_context = CallContext::new()
        .with_app("ext.events.iso")
        .with_instance(second.as_str())
        .with_plugin("ext.events.iso");

    let _ = block_on(first_runtime.invoke_command("emit_ping", HostValue::Null, &first_context));
    let _ = wait_for_non_null(&first_runtime, &first_context);
    assert_eq!(
        read_command(&first_runtime, &first_context, "hits"),
        HostValue::Integer(1)
    );
    assert_eq!(
        read_command(&second_runtime, &second_context, "hits"),
        HostValue::Integer(0)
    );

    // A callback carrying a foreign app, unknown plugin or unknown instance
    // binding cannot emit: the runtime resolves and validates the live caller
    // binding instead of trusting the attached identity strings.
    for spoofed in [
        CallContext::new()
            .with_app("foreign.app")
            .with_instance(first.as_str())
            .with_plugin("ext.events.iso"),
        CallContext::new()
            .with_app("ext.events.iso")
            .with_instance(first.as_str())
            .with_plugin("foreign.plugin"),
        CallContext::new()
            .with_app("ext.events.iso")
            .with_instance("freya.instance.missing")
            .with_plugin("ext.events.iso"),
    ] {
        let _ = block_on(first_runtime.invoke_command("emit_capture", HostValue::Null, &spoofed));
        let captured = wait_for_non_null(&first_runtime, &first_context);
        assert_eq!(captured.get("ok"), Some(&HostValue::Bool(false)));
        let failure = captured
            .get("failure")
            .and_then(HostValue::as_str)
            .unwrap_or_default();
        assert!(
            failure.contains("EVENT_REJECTED"),
            "a spoofed caller binding must be rejected, got `{failure}`"
        );
    }
    assert_eq!(
        read_command(&first_runtime, &first_context, "hits"),
        HostValue::Integer(1)
    );
}

#[test]
fn failed_load_leaves_no_staged_prompt_hook_or_event_contributions() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let package = LuaPackage::new("ext.failed", "1.0.0").with_source(PackageSource::inline(
        r#"
        freya.prompt.register({ id = "failed.section" }, function() return "x" end)
        freya.hooks.register({ name = "failed.hook", mode = "observe" }, function() end)
        freya.events.on("failed.event", function() end)
        error("load must fail after staging")
        "#,
        "@ext.failed/init.lua",
    ));
    let factory = Arc::new(LuaPluginFactory::new(test_host(), package));
    let _error = expect_err(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    assert!(
        factory.package_runtime().is_none(),
        "a failed load must not publish a prompt, hook or event runtime"
    );
}

#[test]
fn prompt_sections_are_not_hardcoded_and_section_text_is_bounded() {
    // The runtime protocol exposes the section byte bound publicly and never
    // synthesizes a section of its own.
    assert_eq!(MAX_PROMPT_SECTION_BYTES, 8192);

    // Test the oversized callback path in isolation: a single section returning
    // more than the bound is rejected with a structured error.
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("ext.prompt.oversize", "1.0.0").with_source(PackageSource::inline(
        r#"
        freya.prompt.register({ id = "huge" }, function()
            return string.rep("x", 9000)
        end)
        "#,
        "@ext.prompt.oversize/init.lua",
    ));
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let error = expect_err(block_on(runtime.collect_prompt_sections(
        &instance,
        PromptSectionRequest::new(HostValue::Null),
    )));
    assert_eq!(error.code(), RuntimeErrorCode::ExtensionRejected);
    assert!(error.to_string().contains("must not exceed"));
}
