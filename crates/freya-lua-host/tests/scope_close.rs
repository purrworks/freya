//! Closing a scope revokes the Lua realm, service, tool and subscription.

mod common;

use std::sync::Arc;

use freya_kernel::{Kernel, KernelError, PluginFactory, ScopeVisibility, ServiceKey};
use freya_lua_host::{
    CallContext, HostValue, LuaHost, LuaPackage, LuaPackageRuntime, LuaPluginFactory, LuaService,
    LuaToolSource,
};
use purr_kit::tool::Registry;

use common::{block_on, expect_err, expect_ok, test_dispatcher};

#[test]
fn closing_the_app_scope_revokes_services_tools_and_refreshes_the_source() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let source = Arc::new(LuaToolSource::new("lua.close.tools"));
    let mut registry = Registry::new();
    registry.add_source(Arc::clone(&source) as Arc<dyn purr_kit::tool::Source>);
    let package = LuaPackage::new("lua.close", "1.0.0")
        .provide("svc")
        .with_source(freya_lua_host::PackageSource::inline(
            r#"
            freya.context.register_service("svc", function() return { alive = true } end)
            freya.events.on("app.ping", function() end)
            freya.tools.register({
                name = "echo",
                description = "echo",
                input_schema = { type = "object" }
            }, function() return { ok = true } end)
            "#,
            "@lua.close/init.lua",
        ));
    let factory = Arc::new(
        LuaPluginFactory::new(Arc::new(LuaHost::new(test_dispatcher())), package)
            .with_tool_source(Arc::clone(&source)),
    );
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    let _refresh = block_on(registry.refresh());
    assert_eq!(registry.definitions().len(), 1);
    let runtime: Arc<LuaPackageRuntime> = match factory.package_runtime() {
        Some(runtime) => runtime,
        None => panic!("the factory did not expose its runtime"),
    };
    let service = expect_ok(scope.resolve(ServiceKey::<dyn LuaService>::from_name("svc")));
    let service = service.into_value();

    scope.close();
    let _drained = block_on(kernel.drain_pending());
    let _refresh = block_on(registry.refresh());
    assert!(registry.definitions().is_empty());
    assert!(source.definitions().is_empty());
    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
    assert!(!runtime.is_active());
    let error = expect_err(scope.resolve(ServiceKey::<dyn LuaService>::from_name("svc")));
    assert!(!error.to_string().is_empty());
    let late = expect_err(block_on(service.call(HostValue::Null, &CallContext::new())));
    assert!(!late.message().is_empty());
    let emit = expect_err::<_, KernelError>(block_on(kernel.emit(
        freya_kernel::EventKey::<HostValue>::notify_named("app.ping"),
        scope.id(),
        Arc::new(HostValue::Null),
    )));
    assert!(!emit.to_string().is_empty());
}

#[test]
fn app_managed_realms_hide_ambient_library_doors() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    for expression in [
        "return io",
        "return os",
        "return debug",
        "return package",
        "return load",
        "return dofile",
        "return loadfile",
        "return require",
        "return collectgarbage",
        "return coroutine",
    ] {
        let value = expect_ok(block_on(realm.eval(
            expression,
            "@test/library",
            CallContext::new(),
        )));
        assert_eq!(
            value,
            HostValue::Null,
            "expression was reachable: {expression}"
        );
    }
    realm.shutdown();
}

#[test]
fn app_managed_realms_keep_the_allowed_library_extensions() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        return {
            table.concat({ "a", "b" }, "-"),
            string.upper("ab"),
            math.floor(2.9),
            utf8.len("hé"),
        }
        "#,
        "@test/allowed-libraries",
        CallContext::new(),
    )));
    assert_eq!(
        value,
        HostValue::Array(vec![
            HostValue::String("a-b".to_owned()),
            HostValue::String("AB".to_owned()),
            HostValue::Integer(2),
            HostValue::Integer(2),
        ])
    );
    realm.shutdown();
}
