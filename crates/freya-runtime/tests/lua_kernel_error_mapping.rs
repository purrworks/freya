//! Lua host failures keep their adapter identity, stable code and message when
//! they cross the kernel boundary.

mod common;
mod support;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use freya_kernel::{
    EventKey, Kernel, KernelError, KernelErrorCode, PluginFactory, ScopeId, ScopeVisibility,
};
use freya_lua_host::LuaHost;
use freya_runtime::{
    HostValue, LuaPackage, LuaPluginFactory, PackageSource, RealmLimits, LUA_HOST_ADAPTER,
};

use common::{block_on, expect_ok};
use support::{expect_err, test_dispatcher};

fn mount_failure(kernel: &Kernel, scope: ScopeId, package: LuaPackage) -> KernelError {
    let factory = Arc::new(LuaPluginFactory::new(
        Arc::new(LuaHost::new(test_dispatcher())),
        package,
    ));
    expect_err(block_on(
        kernel.mount_in(scope, factory as Arc<dyn PluginFactory>),
    ))
}

fn mount_failure_with(
    kernel: &Kernel,
    scope: ScopeId,
    host: LuaHost,
    package: LuaPackage,
) -> KernelError {
    let factory = Arc::new(LuaPluginFactory::new(Arc::new(host), package));
    expect_err(block_on(
        kernel.mount_in(scope, factory as Arc<dyn PluginFactory>),
    ))
}

fn load_failure_source(error: &KernelError) -> &KernelError {
    match error {
        KernelError::PluginLoadFailed {
            source, cleanup, ..
        } => {
            assert!(
                cleanup.is_empty(),
                "the rollback of a failed load had cleanup failures: {cleanup:?}"
            );
            source.as_ref()
        }
        other => panic!("expected a plugin load failure, got {other}"),
    }
}

fn adapter_failure(error: &KernelError) -> (&'static str, &'static str, &str) {
    match error {
        KernelError::AdapterFailed {
            adapter,
            code,
            message,
        } => (*adapter, *code, message.as_str()),
        other => panic!("expected an adapter failure, got {other}"),
    }
}

fn limited_host(limits: RealmLimits) -> LuaHost {
    expect_ok(LuaHost::with_limits(test_dispatcher(), limits))
}

#[test]
fn invalid_lua_syntax_keeps_the_lua_code_and_message_inside_the_load_failure() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let package = LuaPackage::new("lua.syntax", "1.0.0")
        .with_source(PackageSource::inline("local = 1", "@lua.syntax/init.lua"));

    let error = mount_failure(&kernel, scope.id(), package);
    assert_eq!(error.code(), KernelErrorCode::PluginLoadFailed);
    match &error {
        KernelError::PluginLoadFailed { plugin, .. } => assert_eq!(plugin.as_str(), "lua.syntax"),
        other => panic!("expected a plugin load failure, got {other}"),
    }

    let source = load_failure_source(&error);
    assert_ne!(source.code(), KernelErrorCode::InternalStateError);
    let (adapter, code, message) = adapter_failure(source);
    assert_eq!(adapter, LUA_HOST_ADAPTER);
    assert_eq!(code, "PACKAGE_INVALID");
    let lowered = message.to_lowercase();
    assert!(
        lowered.contains("syntax") || lowered.contains("expected"),
        "the syntax failure message was lost: {message}"
    );

    let display = error.to_string();
    assert!(display.contains("PLUGIN_LOAD_FAILED"), "{display}");
    assert!(display.contains("ADAPTER_FAILED"), "{display}");
    assert!(display.contains("PACKAGE_INVALID"), "{display}");
    assert!(!display.contains("internal kernel state"), "{display}");
}

#[test]
fn a_missing_package_file_keeps_the_io_code_and_path() {
    static NEXT_MISSING_PACKAGE: AtomicU64 = AtomicU64::new(1);
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let counter = NEXT_MISSING_PACKAGE.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir()
        .join(format!(
            "freya-lua-host-missing-package-{}-{counter}",
            std::process::id()
        ))
        .join("init.lua");
    assert!(
        !path.exists(),
        "the missing package path must be fresh: {}",
        path.display()
    );
    let package =
        LuaPackage::new("lua.missing", "1.0.0").with_source(PackageSource::file(path.clone()));

    let error = mount_failure(&kernel, scope.id(), package);
    let source = load_failure_source(&error);
    let (adapter, code, message) = adapter_failure(source);
    assert_eq!(adapter, LUA_HOST_ADAPTER);
    assert_eq!(code, "IO");
    assert!(
        message.contains(&path.display().to_string()),
        "the missing path was lost: {message}"
    );
}

#[test]
fn an_invalid_registration_keeps_the_registration_code_and_reason() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let package = LuaPackage::new("lua.registration", "1.0.0").with_source(PackageSource::inline(
        "freya.context.register_service('', function() return nil end)",
        "@lua.registration/init.lua",
    ));

    let error = mount_failure(&kernel, scope.id(), package);
    let source = load_failure_source(&error);
    let (adapter, code, message) = adapter_failure(source);
    assert_eq!(adapter, LUA_HOST_ADAPTER);
    assert_eq!(code, "REGISTRATION_INVALID");
    assert!(
        message.contains("service name"),
        "the registration reason was lost: {message}"
    );
}

#[test]
fn realm_limits_keep_their_instruction_and_memory_codes() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let instruction_limits = RealmLimits {
        max_instructions: 20_000,
        instruction_check_interval: 200,
        ..RealmLimits::default()
    };
    let package = LuaPackage::new("lua.instructions", "1.0.0").with_source(PackageSource::inline(
        "while true do end",
        "@lua.instructions/init.lua",
    ));
    let error = mount_failure_with(
        &kernel,
        scope.id(),
        limited_host(instruction_limits),
        package,
    );
    let source = load_failure_source(&error);
    let (adapter, code, _message) = adapter_failure(source);
    assert_eq!(adapter, LUA_HOST_ADAPTER);
    assert_eq!(code, "INSTRUCTION_LIMIT");

    let memory_limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 100_000_000,
        ..RealmLimits::default()
    };
    let package = LuaPackage::new("lua.memory", "1.0.0").with_source(PackageSource::inline(
        "local t = {}; for i = 1, 1000000 do t[i] = { i } end; return #t",
        "@lua.memory/init.lua",
    ));
    let error = mount_failure_with(&kernel, scope.id(), limited_host(memory_limits), package);
    let source = load_failure_source(&error);
    let (adapter, code, _message) = adapter_failure(source);
    assert_eq!(adapter, LUA_HOST_ADAPTER);
    assert_eq!(code, "MEMORY_LIMIT");
}

#[test]
fn a_failing_notify_handler_is_an_adapter_failure_not_an_internal_state() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let package = LuaPackage::new("lua.notify_error", "1.0.0").with_source(PackageSource::inline(
        "freya.events.on('app.ping', function() error('boom') end)",
        "@lua.notify_error/init.lua",
    ));
    let factory = Arc::new(LuaPluginFactory::new(
        Arc::new(LuaHost::new(test_dispatcher())),
        package,
    ));
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), factory as Arc<dyn PluginFactory>),
    ));

    let report = expect_ok(block_on(kernel.emit(
        EventKey::<HostValue>::notify_named("app.ping"),
        scope.id(),
        Arc::new(HostValue::Null),
    )));
    assert_eq!(report.invoked(), 1);
    let failures = report.failures();
    assert_eq!(failures.len(), 1, "unexpected failures: {failures:?}");
    let failure = &failures[0];
    assert_ne!(failure.code(), KernelErrorCode::InternalStateError);
    let (adapter, code, message) = adapter_failure(failure);
    assert_eq!(adapter, LUA_HOST_ADAPTER);
    assert_eq!(code, "CALLBACK_FAILED");
    assert!(
        message.contains("boom"),
        "the Lua error message was lost: {message}"
    );
}
