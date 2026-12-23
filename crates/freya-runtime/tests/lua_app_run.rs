//! The first end-to-end Lua application path: model, Lua tool and HostValue result.

mod common;

use std::sync::Arc;

use freya_capabilities::ScriptedGenerator;
use freya_runtime::Runtime;
use freya_runtime::{HostValue, LuaPackage, PackageSource};
use purr_kit::inference::Provider;
use purr_kit::message::Message;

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

const APP_SOURCE: &str = r#"
freya.app.command("run", function(input)
    local reply = freya.llm.generate({
        prompt = input.prompt,
        model = "scripted/model"
    })
    local tool = freya.tools.invoke("echo", { text = reply.text })
    return {
        text = reply.text,
        model = reply.model,
        finish = reply.finish,
        tool = tool
    }
end)
"#;

const TOOL_SOURCE: &str = r#"
freya.context.register_service("lua.echo.service", function()
    return { ready = true }
end)
freya.tools.register({
    name = "echo",
    description = "Echo one text field back to the caller",
    input_schema = {
        type = "object",
        properties = { text = { type = "string" } },
        required = { "text" }
    }
}, function(args)
    return { echoed = args.text, realm = "lua-tool" }
end)
"#;

#[test]
fn a_lua_run_calls_a_scripted_model_and_a_lua_tool_through_registry() {
    let generator = Arc::new(expect_ok(ScriptedGenerator::with_text(
        "scripted/model",
        "hello from the fake provider",
    )));
    let provider = Provider::new(Arc::clone(&generator) as Arc<dyn purr_kit::inference::Generator>);
    let runtime = Runtime::new(provider);
    let app = LuaPackage::new("lua.chat.app", "1.0.0")
        .require("lua.echo.service")
        .with_source(PackageSource::inline(APP_SOURCE, "@lua.chat.app/init.lua"));
    let tool = LuaPackage::new("lua.echo.tool", "1.0.0")
        .provide("lua.echo.service")
        .with_source(PackageSource::inline(
            TOOL_SOURCE,
            "@lua.echo.tool/init.lua",
        ));

    let instance = expect_ok(block_on(runtime.start_app(app, vec![tool])));
    grant_tool_call(&runtime, &instance, "lua.chat.app");
    let mut input = std::collections::BTreeMap::new();
    let _previous = input.insert(
        "prompt".to_owned(),
        HostValue::String("say hello".to_owned()),
    );
    let outcome = expect_ok(block_on(runtime.run(
        &instance,
        "run",
        HostValue::Map(input),
    )));
    let value = outcome.value();
    assert_eq!(
        value.get("text"),
        Some(&HostValue::String(
            "hello from the fake provider".to_owned()
        ))
    );
    assert_eq!(
        value.get("model"),
        Some(&HostValue::String("scripted/model".to_owned()))
    );
    assert_eq!(
        value.get("finish"),
        Some(&HostValue::String("stop".to_owned()))
    );
    let tool = match value.get("tool") {
        Some(tool) => tool,
        None => panic!("the Lua run did not return the tool result"),
    };
    assert_eq!(
        tool.get("echoed"),
        Some(&HostValue::String(
            "hello from the fake provider".to_owned()
        ))
    );
    assert_eq!(
        tool.get("realm"),
        Some(&HostValue::String("lua-tool".to_owned()))
    );

    let requests = generator.requests();
    assert_eq!(requests.len(), 1, "the fake provider saw one real request");
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[0].messages[0], Message::user("say hello"));
    let models = generator.models();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].as_str(), "scripted/model");

    let report = expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(report.scope_closed());
    assert_eq!(report.remaining_tools(), 0);
}

const MISSING_MODEL_SOURCE: &str = r#"
freya.app.command("run", function(input)
    return freya.llm.generate({ prompt = input.prompt })
end)
"#;

#[test]
fn a_model_call_without_a_model_reference_is_rejected() {
    let generator = Arc::new(expect_ok(ScriptedGenerator::with_text(
        "scripted/model",
        "unused",
    )));
    let provider = Provider::new(Arc::clone(&generator) as Arc<dyn purr_kit::inference::Generator>);
    let runtime = Runtime::new(provider);
    let app = LuaPackage::new("lua.no.model", "1.0.0").with_source(PackageSource::inline(
        MISSING_MODEL_SOURCE,
        "@lua.no.model/init.lua",
    ));

    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let mut input = std::collections::BTreeMap::new();
    let _previous = input.insert(
        "prompt".to_owned(),
        HostValue::String("say hello".to_owned()),
    );
    let error = match block_on(runtime.run(&instance, "run", HostValue::Map(input))) {
        Ok(_) => panic!("a model call without a model reference must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.code(), freya_runtime::RuntimeErrorCode::LuaFailed);
    assert!(
        error.message().contains("model reference is required"),
        "the failure must explain the missing model: {}",
        error.message()
    );
    assert_eq!(generator.request_count(), 0);
}
