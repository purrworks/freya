//! Late Lua results are discarded and do not continue a cancelled run.

mod common;

use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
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

const APP_SOURCE: &str = r#"
local tool_calls = 0
local completed = {}
freya.events.on("freya.run.completed", function(event)
    completed[event.payload.run] = true
end)
freya.tools.register({
    name = "echo",
    description = "Increment the call counter",
    input_schema = { type = "object" }
}, function(args)
    tool_calls = tool_calls + 1
    return { calls = tool_calls, text = args.text }
end)
freya.app.command("run", function(input)
    local reply = freya.llm.generate({ prompt = input.prompt, model = "scripted/model" })
    freya.tools.invoke("echo", { text = reply.text })
    return { text = reply.text, calls = tool_calls }
end)
freya.app.command("calls", function()
    return { calls = tool_calls }
end)
freya.app.command("completed", function(input)
    return { completed = completed[input.run] == true }
end)
"#;

#[test]
fn cancelling_a_pending_run_discards_the_late_result_and_tool_call() {
    let gate = ScriptedGate::new();
    let (entered, entry_wait) = channel();
    let generator = Arc::new(
        expect_ok(ScriptedGenerator::with_text(
            "scripted/model",
            "late answer",
        ))
        .with_gate(gate.clone())
        .with_entry_signal(entered),
    );
    let provider = Provider::new(Arc::clone(&generator) as Arc<dyn purr_kit::inference::Generator>);
    let runtime = Runtime::new(provider);
    let app = LuaPackage::new("lua.cancel.app", "1.0.0").with_source(PackageSource::inline(
        APP_SOURCE,
        "@lua.cancel.app/init.lua",
    ));
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    grant_tool_call(&runtime, &instance, "lua.cancel.app");

    let mut input = std::collections::BTreeMap::new();
    let _previous = input.insert("prompt".to_owned(), HostValue::String("go".to_owned()));
    let handle = expect_ok(runtime.start_run(&instance, "run", HostValue::Map(input)));
    let run_id = handle.id().clone();
    match entry_wait.recv_timeout(Duration::from_secs(5)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the scripted provider was never entered"),
        Err(RecvTimeoutError::Disconnected) => panic!("the scripted provider signal disconnected"),
    }
    assert!(runtime.cancel_run(&run_id));
    gate.open();
    let error = expect_err(block_on(handle.wait()));
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));

    let calls = expect_ok(block_on(runtime.run(&instance, "calls", HostValue::Null)));
    assert_eq!(
        calls.value().get("calls").and_then(HostValue::as_i64),
        Some(0)
    );
    let mut query = std::collections::BTreeMap::new();
    let _previous = query.insert(
        "run".to_owned(),
        HostValue::String(run_id.as_str().to_owned()),
    );
    let completed = expect_ok(block_on(runtime.run(
        &instance,
        "completed",
        HostValue::Map(query),
    )));
    assert_eq!(
        completed.value().get("completed"),
        Some(&HostValue::Bool(false)),
        "the cancelled run published no completion event"
    );
}

#[test]
fn dropping_a_run_handle_cancels_it_before_the_late_result() {
    let gate = ScriptedGate::new();
    let (entered, entry_wait) = channel();
    let generator = Arc::new(
        expect_ok(ScriptedGenerator::with_text(
            "scripted/model",
            "dropped answer",
        ))
        .with_gate(gate.clone())
        .with_entry_signal(entered),
    );
    let provider = Provider::new(Arc::clone(&generator) as Arc<dyn purr_kit::inference::Generator>);
    let runtime = Runtime::new(provider);
    let app = LuaPackage::new("lua.cancel.drop", "1.0.0").with_source(PackageSource::inline(
        APP_SOURCE,
        "@lua.cancel.drop/init.lua",
    ));
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    grant_tool_call(&runtime, &instance, "lua.cancel.drop");

    let mut input = std::collections::BTreeMap::new();
    let _previous = input.insert("prompt".to_owned(), HostValue::String("go".to_owned()));
    let handle = expect_ok(runtime.start_run(&instance, "run", HostValue::Map(input)));
    let run_id = handle.id().clone();
    match entry_wait.recv_timeout(Duration::from_secs(5)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the scripted provider was never entered"),
        Err(RecvTimeoutError::Disconnected) => panic!("the scripted provider signal disconnected"),
    }
    drop(handle);
    assert!(!runtime.is_run_active(&run_id));
    gate.open();

    let calls = expect_ok(block_on(runtime.run(&instance, "calls", HostValue::Null)));
    assert_eq!(
        calls.value().get("calls").and_then(HostValue::as_i64),
        Some(0)
    );
    let mut query = std::collections::BTreeMap::new();
    let _previous = query.insert(
        "run".to_owned(),
        HostValue::String(run_id.as_str().to_owned()),
    );
    let completed = expect_ok(block_on(runtime.run(
        &instance,
        "completed",
        HostValue::Map(query),
    )));
    assert_eq!(
        completed.value().get("completed"),
        Some(&HostValue::Bool(false)),
        "the dropped run published no completion event"
    );
}
