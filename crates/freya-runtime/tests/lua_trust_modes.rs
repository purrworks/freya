//! Runtime trust-mode guard and explicit Host Trusted package wiring tests.

mod common;
mod support;

use std::sync::Arc;

use freya_kernel::{Kernel, PluginFactory, ScopeVisibility};
use freya_lua_host::LuaHost;
use freya_runtime::{
    CallContext, HostValue, LuaHostErrorCode, LuaPackage, LuaPackageRuntime, LuaPluginFactory,
    PackageSource, RealmTrustMode, Runtime, RuntimeErrorCode,
};

use common::{block_on, expect_ok};
use support::{expect_err, test_dispatcher};

const DOOR_PROBE_SOURCE: &str = r#"
local assignment_ok = pcall(function()
    freya.trust_mode = "host_trusted"
end)
freya.app.command("probe", function()
    return {
        io_available = io ~= nil,
        os_available = os ~= nil,
        package_available = package ~= nil,
        load_available = load ~= nil,
        coroutine_available = coroutine ~= nil,
        debug_available = debug ~= nil,
        require_type = type(require),
        require_readonly = not pcall(function() require = nil end),
        assignment_ok = assignment_ok,
    }
end)
"#;

fn mount_factory(
    package: LuaPackage,
) -> (
    Kernel,
    freya_kernel::Scope,
    Arc<LuaPluginFactory>,
    Arc<LuaPackageRuntime>,
) {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let factory = Arc::new(LuaPluginFactory::new(
        Arc::new(LuaHost::new(test_dispatcher())),
        package,
    ));
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    let runtime = match factory.package_runtime() {
        Some(runtime) => runtime,
        None => panic!("the mounted factory did not expose its runtime"),
    };
    (kernel, scope, factory, runtime)
}

fn assert_probe(value: &HostValue, key: &str, expected: bool, context: &str) {
    assert_eq!(
        value.get(key),
        Some(&HostValue::Bool(expected)),
        "{context}: unexpected `{key}` in {value:?}"
    );
}

#[test]
fn a_runtime_started_app_remains_app_managed() {
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("lua.trust.default", "1.0.0").with_source(PackageSource::inline(
        DOOR_PROBE_SOURCE,
        "@lua.trust.default/init.lua",
    ));
    assert_eq!(app.trust_mode(), RealmTrustMode::AppManaged);
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let outcome = expect_ok(block_on(runtime.run(&instance, "probe", HostValue::Null)));
    let value = outcome.value();
    for key in [
        "io_available",
        "os_available",
        "package_available",
        "load_available",
        "coroutine_available",
        "debug_available",
        "assignment_ok",
    ] {
        assert_probe(value, key, false, "runtime default app");
    }
    assert_eq!(
        value.get("require_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_probe(value, "require_readonly", true, "runtime default app");
    let _report = expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn a_default_factory_package_mounts_an_app_managed_realm() {
    let package = LuaPackage::new("lua.trust.factory.default", "1.0.0").with_source(
        PackageSource::inline(DOOR_PROBE_SOURCE, "@lua.trust.factory.default/init.lua"),
    );
    assert_eq!(package.trust_mode(), RealmTrustMode::AppManaged);
    let (_kernel, _scope, _factory, runtime) = mount_factory(package);
    let value = expect_ok(block_on(runtime.invoke_command(
        "probe",
        HostValue::Null,
        &CallContext::new(),
    )));
    for key in [
        "io_available",
        "os_available",
        "package_available",
        "load_available",
        "coroutine_available",
        "debug_available",
        "assignment_ok",
    ] {
        assert_probe(&value, key, false, "default factory package");
    }
    assert_eq!(
        value.get("require_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_probe(&value, "require_readonly", true, "default factory package");
}

#[test]
fn an_explicitly_trusted_host_package_mounts_a_host_trusted_realm() {
    let package = LuaPackage::new("lua.host_trusted.plugin", "1.0.0")
        .with_trust_mode(RealmTrustMode::HostTrusted)
        .with_source(PackageSource::inline(
            r#"
            freya.app.command("probe", function()
                return {
                    io_available = io ~= nil,
                    os_available = os ~= nil,
                    package_available = package ~= nil,
                    load_answer = assert(load("return 6 * 7"))(),
                    coroutine_available = coroutine ~= nil,
                    debug_available = debug ~= nil,
                }
            end)
            "#,
            "@lua.host_trusted.plugin/init.lua",
        ));
    assert_eq!(package.trust_mode(), RealmTrustMode::HostTrusted);
    let (kernel, scope, _factory, runtime) = mount_factory(package);
    let value = expect_ok(block_on(runtime.invoke_command(
        "probe",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_probe(&value, "io_available", true, "trusted host package");
    assert_probe(&value, "os_available", true, "trusted host package");
    assert_probe(&value, "package_available", true, "trusted host package");
    assert_probe(&value, "coroutine_available", true, "trusted host package");
    assert_probe(&value, "debug_available", false, "trusted host package");
    assert_eq!(value.get("load_answer"), Some(&HostValue::Integer(42)));

    let _unloaded = expect_ok(block_on(kernel.unload_in(
        scope.id(),
        freya_kernel::PluginId::new("lua.host_trusted.plugin"),
    )));
    assert!(!runtime.is_active());
}

#[test]
fn start_app_rejects_host_trusted_app_and_private_plugins() {
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("lua.trusted.app", "1.0.0")
        .with_trust_mode(RealmTrustMode::HostTrusted)
        .with_source(PackageSource::inline("", "@lua.trusted.app/init.lua"));
    let error = expect_err(block_on(runtime.start_app(app, Vec::new())));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    assert!(
        error.message().contains("host_trusted"),
        "the rejection must name the requested trust mode: {}",
        error.message()
    );

    let app = LuaPackage::new("lua.trusted.private_app", "1.0.0").with_source(
        PackageSource::inline("", "@lua.trusted.private_app/init.lua"),
    );
    let plugin = LuaPackage::new("lua.trusted.private_plugin", "1.0.0")
        .with_trust_mode(RealmTrustMode::HostTrusted)
        .with_source(PackageSource::inline(
            "",
            "@lua.trusted.private_plugin/init.lua",
        ));
    let error = expect_err(block_on(runtime.start_app(app, vec![plugin])));
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    assert!(
        error.message().contains("host_trusted"),
        "the rejection must name the requested trust mode: {}",
        error.message()
    );
}

#[test]
fn worker_sandboxed_package_configuration_fails_closed() {
    let package = LuaPackage::new("lua.worker.planned", "1.0.0")
        .with_trust_mode(RealmTrustMode::WorkerSandboxed);
    let error = expect_err(package.validate());
    assert_eq!(error.code(), LuaHostErrorCode::InvalidConfig);

    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let factory = Arc::new(LuaPluginFactory::new(
        Arc::new(LuaHost::new(test_dispatcher())),
        package,
    ));
    let error = expect_err(block_on(
        kernel.mount_in(scope.id(), factory as Arc<dyn PluginFactory>),
    ));
    assert!(
        error.to_string().contains("INVALID_CONFIG"),
        "an unsupported trust mode must fail activation: {error}"
    );
}
