//! Two app scopes keep the same dynamic package, service, event and tool names isolated.

mod common;

use std::sync::Arc;

use freya_capabilities::ScriptedGenerator;
use freya_runtime::Runtime;
use freya_runtime::{HostValue, LuaPackage, PackageSource};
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

fn app_source(tag: &str) -> String {
    format!(
        r#"
local tag = "{tag}"
local last = nil
freya.context.register_service("identity", function()
    return {{ side = tag }}
end)
freya.tools.register({{
    name = "echo",
    description = "Echo one field and the owning side",
    input_schema = {{ type = "object" }}
}}, function(args)
    return {{ side = tag, text = args.text }}
end)
freya.events.on("app.ping", function(event)
    last = event.payload
end)
freya.app.command("value", function()
    return {{ side = tag, last = last }}
end)
"#
    )
}

fn package(tag: &str) -> LuaPackage {
    LuaPackage::new("lua.isolated.app", "1.0.0")
        .provide("identity")
        .with_source(PackageSource::inline(
            app_source(tag),
            format!("@lua.isolated.app/{tag}.lua"),
        ))
}

#[test]
fn two_instances_do_not_share_services_events_or_tools() {
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "unused"));
    let provider = Provider::new(Arc::new(generator) as Arc<dyn purr_kit::inference::Generator>);
    let runtime = Runtime::new(provider);
    let left = expect_ok(block_on(runtime.start_app(package("left"), Vec::new())));
    let right = expect_ok(block_on(runtime.start_app(package("right"), Vec::new())));
    grant_tool_call(&runtime, &left, "lua.isolated.app");
    grant_tool_call(&runtime, &right, "lua.isolated.app");

    let left_service = expect_ok(block_on(runtime.call_service(
        &left,
        "identity",
        HostValue::Null,
    )));
    let right_service = expect_ok(block_on(runtime.call_service(
        &right,
        "identity",
        HostValue::Null,
    )));
    assert_eq!(
        left_service.get("side"),
        Some(&HostValue::String("left".to_owned()))
    );
    assert_eq!(
        right_service.get("side"),
        Some(&HostValue::String("right".to_owned()))
    );

    let mut arguments = std::collections::BTreeMap::new();
    let _previous = arguments.insert("text".to_owned(), HostValue::String("hi".to_owned()));
    let left_tool = expect_ok(block_on(runtime.invoke_tool(
        &left,
        "echo",
        HostValue::Map(arguments.clone()),
    )));
    let right_tool = expect_ok(block_on(runtime.invoke_tool(
        &right,
        "echo",
        HostValue::Map(arguments),
    )));
    assert_eq!(
        left_tool.get("side"),
        Some(&HostValue::String("left".to_owned()))
    );
    assert_eq!(
        right_tool.get("side"),
        Some(&HostValue::String("right".to_owned()))
    );

    let invoked = expect_ok(block_on(runtime.emit(
        &left,
        "app.ping",
        HostValue::String("left-event".to_owned()),
    )));
    assert_eq!(invoked, 1);
    let left_value = expect_ok(block_on(runtime.run(&left, "value", HostValue::Null)));
    let right_value = expect_ok(block_on(runtime.run(&right, "value", HostValue::Null)));
    assert_eq!(
        left_value.value().get("last"),
        Some(&HostValue::String("left-event".to_owned()))
    );
    assert!(right_value.value().get("last").is_none());

    let left_report = expect_ok(block_on(runtime.stop_app(&left)));
    let right_report = expect_ok(block_on(runtime.stop_app(&right)));
    assert!(left_report.scope_closed());
    assert_eq!(left_report.remaining_tools(), 0);
    assert!(right_report.scope_closed());
    assert_eq!(right_report.remaining_tools(), 0);
}
