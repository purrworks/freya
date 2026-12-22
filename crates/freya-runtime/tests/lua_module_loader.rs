//! Runtime integration for the host-controlled package-local module loader.

mod common;
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use freya_kernel::{Kernel, PluginFactory, ScopeVisibility};
use freya_lua_host::LuaHost;
use freya_runtime::{
    CallContext, HostValue, LuaHostErrorCode, LuaPackage, LuaPluginFactory, PackageSource, Runtime,
};

use common::{block_on, expect_ok};
use support::{expect_err, test_dispatcher};

static NEXT_TEMP_PACKAGE: AtomicU64 = AtomicU64::new(1);

struct TempPackage {
    root: PathBuf,
}

impl TempPackage {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_PACKAGE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "freya-runtime-module-{label}-{}-{counter}",
            std::process::id()
        ));
        if let Err(error) = fs::create_dir_all(&root) {
            panic!("cannot create temp package `{}`: {error}", root.display());
        }
        Self { root }
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                panic!("cannot create `{}`: {error}", parent.display());
            }
        }
        if let Err(error) = fs::write(&path, content) {
            panic!("cannot write `{}`: {error}", path.display());
        }
    }
}

impl Drop for TempPackage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_file_package_loads_package_local_modules_through_the_host_require() {
    let package = TempPackage::new("file-entry");
    package.write(
        "lib/greeting.lua",
        r#"
        return {
            encoded = freya.json.encode({ message = "hello" }),
            require_type = type(require),
            package_available = package ~= nil
        }
        "#,
    );
    package.write(
        "init.lua",
        r#"
        local greeting = require("lib.greeting")
        freya.app.command("probe", function()
            return {
                encoded = greeting.encoded,
                require_type = greeting.require_type,
                package_available = greeting.package_available
            }
        end)
        "#,
    );
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("lua.module.file", "1.0.0")
        .with_source(PackageSource::file(package.root().join("init.lua")));
    let instance = expect_ok(block_on(runtime.start_app(app.clone(), Vec::new())));
    let outcome = expect_ok(block_on(runtime.run(&instance, "probe", HostValue::Null)));
    let value = outcome.value();
    assert_eq!(
        value.get("encoded"),
        Some(&HostValue::String("{\"message\":\"hello\"}".to_owned()))
    );
    assert_eq!(
        value.get("require_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(
        value.get("package_available"),
        Some(&HostValue::Bool(false))
    );
    let _report = expect_ok(block_on(runtime.stop_app(&instance)));

    let restarted = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let restarted_outcome = expect_ok(block_on(runtime.run(&restarted, "probe", HostValue::Null)));
    assert_eq!(
        restarted_outcome.value().get("encoded"),
        Some(&HostValue::String("{\"message\":\"hello\"}".to_owned()))
    );
    let _report = expect_ok(block_on(runtime.stop_app(&restarted)));
}

#[test]
fn an_inline_package_without_a_module_root_rejects_module_requires_cleanly() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let package = LuaPackage::new("lua.module.inline", "1.0.0").with_source(PackageSource::inline(
        r#"
            freya.app.command("probe", function()
                return require("lib.util")
            end)
            "#,
        "@lua.module.inline/init.lua",
    ));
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
    let error = expect_err(block_on(runtime.invoke_command(
        "probe",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ModuleInvalid);
    assert!(error.message().contains("lib.util"));
    assert!(error.message().contains("module root"));
}

#[test]
fn a_file_package_with_an_explicit_module_root_reads_modules_under_that_root() {
    let package = TempPackage::new("explicit-root");
    package.write("lib/value.lua", r#"return { value = "explicit-root" }"#);
    package.write(
        "host/init.lua",
        r#"
        local value = require("lib.value")
        freya.app.command("probe", function()
            return { value = value.value }
        end)
        "#,
    );
    let source =
        PackageSource::file(package.root().join("host/init.lua")).with_module_root(package.root());
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("lua.module.explicit_root", "1.0.0").with_source(source);
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let outcome = expect_ok(block_on(runtime.run(&instance, "probe", HostValue::Null)));
    assert_eq!(
        outcome.value().get("value"),
        Some(&HostValue::String("explicit-root".to_owned()))
    );
    let _report = expect_ok(block_on(runtime.stop_app(&instance)));
}
