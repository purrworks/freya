//! A same-realm tool invocation fails structurally instead of deadlocking.

mod common;

use std::sync::Arc;

use freya_capabilities::ScriptedGenerator;
use freya_runtime::{HostValue, LuaPackage, PackageSource};
use freya_runtime::{Runtime, RuntimeErrorCode};
use purr_kit::inference::Provider;

use common::{block_on, expect_ok};

fn grant_tool_call(
    runtime: &freya_runtime::RuntimeHandle,
    instance: &freya_runtime::AppInstanceId,
    plugin: &str,
) {
    let _subject = expect_ok(runtime.declare_plugin_capabilities(
        instance,
        plugin,
        freya_runtime::CapabilityDeclaration::new([freya_runtime::CapabilityRequest::ToolCall]),
    ));
    let _grants = expect_ok(runtime.approve_plugin_capabilities(
        instance,
        plugin,
        [freya_runtime::CapabilityGrant::ToolCall],
    ));
}

fn expect_err<T, E>(result: Result<T, E>) -> E {
    match result {
        Ok(_) => panic!("expected an error, got a successful result"),
        Err(error) => error,
    }
}

const SOURCE: &str = r#"
freya.tools.register({
    name = "echo",
    description = "Echo",
    input_schema = { type = "object" }
}, function(args)
    return { text = args.text }
end)
freya.app.command("run", function()
    return freya.tools.invoke("echo", { text = "same realm" })
end)
"#;

#[test]
fn a_lua_tool_cannot_reenter_its_own_realm_through_the_host_dispatcher() {
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "unused"));
    let provider = Provider::new(Arc::new(generator) as Arc<dyn purr_kit::inference::Generator>);
    let runtime = Runtime::new(provider);
    let app = LuaPackage::new("lua.reentrant", "1.0.0")
        .with_source(PackageSource::inline(SOURCE, "@lua.reentrant/init.lua"));
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    grant_tool_call(&runtime, &instance, "lua.reentrant");
    let error = expect_err(block_on(runtime.run(&instance, "run", HostValue::Null)));
    assert_eq!(error.code(), RuntimeErrorCode::LuaFailed);
    assert!(
        error.message().contains("reentrantly"),
        "unexpected error: {}",
        error.message()
    );
    let _report = expect_ok(block_on(runtime.stop_app(&instance)));
}
