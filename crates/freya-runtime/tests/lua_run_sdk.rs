//! `freya.run` identity and cooperative steer input consumption through a
//! real runtime.
//!
//! The runs stay open deterministically behind a gated scripted provider: the
//! entry signal proves Lua reached the host call after `freya.run.take_input`
//! returned nil on an empty queue, the host steers while the gate is closed,
//! and opening the gate lets Lua drain the queued inputs in order.

mod common;

use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    AppInstanceId, CallContext, HostValue, LuaHostError, LuaHostErrorCode, LuaPackage,
    LuaPackageRuntime, PackageSource, RunHandle, RunId, RunInputSequence, RunProtocolVersion,
    RunSteerRequest, Runtime, RuntimeErrorCode,
};
use purr_kit::inference::Provider;

use common::{block_on, expect_ok};

const APP_SOURCE: &str = r#"
freya.app.command("drain", function(input)
    local id = freya.run.id()
    local before = freya.run.take_input()
    local reply = freya.llm.generate({
        prompt = input.prompt,
        model = "scripted/model"
    })
    local first = freya.run.take_input()
    local second = freya.run.take_input()
    local third = freya.run.take_input()
    return {
        id = id,
        before_is_nil = before == nil,
        first = first,
        second = second,
        third_is_nil = third == nil,
        text = reply.text
    }
end)

freya.app.command("cancel_drain", function(input)
    local id = freya.run.id()
    local ok_generate, generate_error = pcall(function()
        return freya.llm.generate({
            prompt = input.prompt,
            model = "scripted/model"
        })
    end)
    local ok_input, input_error = pcall(function()
        return freya.run.take_input()
    end)
    last_result = {
        id = id,
        generate_ok = ok_generate,
        generate_error = tostring(generate_error),
        input_ok = ok_input,
        input_error = tostring(input_error)
    }
    return { finished = true }
end)

freya.app.command("hold", function(input)
    local reply = freya.llm.generate({
        prompt = input.prompt,
        model = "scripted/model"
    })
    return { text = reply.text }
end)

freya.app.command("take", function()
    return { value = freya.run.take_input() }
end)

freya.app.command("read_last", function()
    if last_result == nil then
        return { present = false }
    end
    return {
        present = true,
        id = last_result.id,
        generate_ok = last_result.generate_ok,
        generate_error = last_result.generate_error,
        input_ok = last_result.input_ok,
        input_error = last_result.input_error
    }
end)
"#;

const OTHER_SOURCE: &str = r#"
freya.app.command("take", function()
    return { value = freya.run.take_input() }
end)
"#;

fn expect_err<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> E {
    match result {
        Ok(_) => panic!("{label}: expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn gated_runtime() -> (Runtime, ScriptedGate, Receiver<()>) {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator
            .with_gate(gate.clone())
            .with_entry_signal(entered_tx),
        Err(error) => panic!("the scripted generator could not be built: {error}"),
    };
    (
        Runtime::new(Provider::new(Arc::new(generator))),
        gate,
        entered_rx,
    )
}

fn start_app(runtime: &Runtime, id: &str, source: &str) -> AppInstanceId {
    let package = LuaPackage::new(id, "1.0.0")
        .with_source(PackageSource::inline(source, format!("@{id}/init.lua")));
    expect_ok(block_on(runtime.start_app(package, Vec::new())))
}

fn app_runtime(runtime: &Runtime, instance: &AppInstanceId) -> Arc<LuaPackageRuntime> {
    match runtime.app_runtime(instance) {
        Some(runtime) => runtime,
        None => panic!("the app instance has no active Lua runtime"),
    }
}

fn wait_entered(entered: &Receiver<()>) {
    match entered.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the scripted provider was never entered"),
        Err(RecvTimeoutError::Disconnected) => panic!("the provider entry signal disconnected"),
    }
}

fn start_gated_run(
    runtime: &Runtime,
    instance: &AppInstanceId,
    command: &str,
    entered: &Receiver<()>,
) -> RunHandle {
    let input = HostValue::map([("prompt".to_owned(), HostValue::String("go".to_owned()))]);
    let handle = expect_ok(runtime.start_run(instance, command, input));
    wait_entered(entered);
    handle
}

fn steer(runtime: &Runtime, run_id: &RunId, input: HostValue) -> RunInputSequence {
    let receipt = expect_ok(runtime.steer_run(RunSteerRequest::new(run_id.clone(), input)));
    assert_eq!(receipt.protocol_version(), RunProtocolVersion::V1);
    assert_eq!(receipt.run_id(), run_id);
    receipt.sequence()
}

fn next_sequence(sequence: RunInputSequence) -> RunInputSequence {
    match sequence.next() {
        Some(next) => next,
        None => panic!("the test sequence space was unexpectedly exhausted"),
    }
}

fn context_for(app: &str, instance: &AppInstanceId, plugin: &str, run: &str) -> CallContext {
    CallContext::new()
        .with_app(app)
        .with_instance(instance.as_str())
        .with_run(run)
        .with_plugin(plugin)
}

#[test]
fn active_run_drains_steered_inputs_in_order_and_rejects_foreign_terminal_bindings() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.sdk", APP_SOURCE);
    let other_instance = start_app(&runtime, "lua.run.sdk.other", OTHER_SOURCE);
    let app = app_runtime(&runtime, &instance);
    let other_app = app_runtime(&runtime, &other_instance);
    let plugin = app.plugin_id().as_str().to_owned();
    let other_plugin = other_app.plugin_id().as_str().to_owned();

    let handle = start_gated_run(&runtime, &instance, "drain", &entered);
    let run_id = handle.id().clone();
    assert!(runtime.is_run_active(&run_id));

    let first_sequence = steer(
        &runtime,
        &run_id,
        HostValue::String("focus on tests".to_owned()),
    );
    let second_sequence = steer(
        &runtime,
        &run_id,
        HostValue::map([("count".to_owned(), HostValue::Integer(2))]),
    );
    assert_eq!(first_sequence, RunInputSequence::FIRST);
    assert_eq!(next_sequence(first_sequence), second_sequence);

    let foreign_context = context_for(
        "lua.run.sdk.other",
        &other_instance,
        &other_plugin,
        run_id.as_str(),
    );
    let foreign_error = expect_err(
        block_on(other_app.invoke_command("take", HostValue::Null, &foreign_context)),
        "a sibling instance must not consume the active run input",
    );
    assert_eq!(foreign_error.code(), LuaHostErrorCode::RunInputRejected);

    let unknown_context = context_for(
        "lua.run.sdk.other",
        &other_instance,
        &other_plugin,
        "freya.run.foreign",
    );
    let unknown_error = expect_err(
        block_on(other_app.invoke_command("take", HostValue::Null, &unknown_context)),
        "a foreign run identity must be rejected",
    );
    assert_eq!(unknown_error.code(), LuaHostErrorCode::RunInputRejected);

    let foreign_plugin_context =
        context_for("lua.run.sdk", &instance, &other_plugin, run_id.as_str());
    let foreign_plugin_error = expect_err(
        block_on(other_app.invoke_command("take", HostValue::Null, &foreign_plugin_context)),
        "a foreign plugin must not consume the active run input",
    );
    assert_eq!(
        foreign_plugin_error.code(),
        LuaHostErrorCode::RunInputRejected
    );

    gate.open();
    let outcome = expect_ok(block_on(handle.wait()));
    assert_eq!(outcome.run(), &run_id);
    assert_eq!(outcome.instance(), &instance);
    assert_eq!(
        outcome.value().get("id"),
        Some(&HostValue::String(run_id.as_str().to_owned())),
        "freya.run.id() must match the RunHandle identity"
    );
    assert_eq!(
        outcome.value().get("before_is_nil"),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(
        outcome.value().get("first"),
        Some(&HostValue::String("focus on tests".to_owned())),
        "the foreign attempt must not consume the first queued input"
    );
    assert_eq!(
        outcome.value().get("second"),
        Some(&HostValue::map([(
            "count".to_owned(),
            HostValue::Integer(2)
        )]))
    );
    assert_eq!(
        outcome.value().get("third_is_nil"),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(
        outcome.value().get("text"),
        Some(&HostValue::String("answer".to_owned()))
    );
    assert!(!runtime.is_run_active(&run_id));

    let steer_error = expect_err(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Null)),
        "steer after completion",
    );
    assert_eq!(steer_error.code(), RuntimeErrorCode::RunInputRejected);
    let terminal_context = context_for("lua.run.sdk", &instance, &plugin, run_id.as_str());
    let take_error = expect_err(
        runtime.take_run_input_for_context(&terminal_context),
        "context take after completion",
    );
    assert_eq!(take_error.code(), RuntimeErrorCode::RunInputRejected);

    let terminal_lua_error = expect_err(
        block_on(app.invoke_command("take", HostValue::Null, &terminal_context)),
        "Lua take_input after the run became terminal",
    );
    assert_eq!(
        terminal_lua_error.code(),
        LuaHostErrorCode::RunInputRejected
    );

    expect_ok(block_on(runtime.stop_app(&instance)));
    expect_ok(block_on(runtime.stop_app(&other_instance)));
}

#[test]
fn cancelling_a_run_rejects_take_input_with_cancelled_and_clears_pending_input() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.sdk", APP_SOURCE);
    let app = app_runtime(&runtime, &instance);
    let plugin = app.plugin_id().as_str().to_owned();

    let handle = start_gated_run(&runtime, &instance, "cancel_drain", &entered);
    let run_id = handle.id().clone();
    assert_eq!(
        steer(
            &runtime,
            &run_id,
            HostValue::String("queued before cancel".to_owned())
        ),
        RunInputSequence::FIRST
    );
    assert!(runtime.cancel_run(&run_id));
    gate.open();

    let error = expect_err(block_on(handle.wait()), "waiting for the cancelled run");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));

    let last = expect_ok(block_on(app.invoke_command(
        "read_last",
        HostValue::Null,
        &CallContext::new(),
    )));
    assert_eq!(last.get("present"), Some(&HostValue::Bool(true)));
    assert_eq!(
        last.get("id"),
        Some(&HostValue::String(run_id.as_str().to_owned()))
    );
    assert_eq!(last.get("generate_ok"), Some(&HostValue::Bool(false)));
    let generate_error = match last.get("generate_error").and_then(HostValue::as_str) {
        Some(message) => message,
        None => panic!("the cancelled generate error was lost: {last:?}"),
    };
    assert!(
        generate_error.contains("[CANCELLED]"),
        "the cancellation code was lost: {generate_error}"
    );
    assert_eq!(last.get("input_ok"), Some(&HostValue::Bool(false)));
    let input_error = match last.get("input_error").and_then(HostValue::as_str) {
        Some(message) => message,
        None => panic!("the cancelled take_input error was lost: {last:?}"),
    };
    assert!(
        input_error.contains("[CANCELLED]"),
        "the cancelled take_input code was lost: {input_error}"
    );

    let steer_error = expect_err(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Null)),
        "steer after cancel",
    );
    assert_eq!(steer_error.code(), RuntimeErrorCode::RunInputRejected);
    let take_error = expect_err(
        runtime.take_run_input(&instance, &run_id),
        "take after cancel",
    );
    assert_eq!(take_error.code(), RuntimeErrorCode::RunInputRejected);
    let context = context_for("lua.run.sdk", &instance, &plugin, run_id.as_str());
    let context_error = expect_err(
        runtime.take_run_input_for_context(&context),
        "context take after cancel",
    );
    assert_eq!(context_error.code(), RuntimeErrorCode::RunInputRejected);

    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn stopping_an_instance_rejects_lua_take_input_for_its_stopped_context() {
    let (runtime, gate, entered) = gated_runtime();
    let instance = start_app(&runtime, "lua.run.sdk", APP_SOURCE);
    let other_instance = start_app(&runtime, "lua.run.sdk.other", OTHER_SOURCE);
    let other_app = app_runtime(&runtime, &other_instance);
    let plugin = app_runtime(&runtime, &instance)
        .plugin_id()
        .as_str()
        .to_owned();
    let other_plugin = other_app.plugin_id().as_str().to_owned();

    let handle = start_gated_run(&runtime, &instance, "hold", &entered);
    let run_id = handle.id().clone();
    assert_eq!(
        steer(&runtime, &run_id, HostValue::String("pending".to_owned())),
        RunInputSequence::FIRST
    );

    let report = expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(report.scope_closed());
    gate.open();
    let error = expect_err(block_on(handle.wait()), "waiting after stop_app");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));

    let steer_error = expect_err(
        runtime.steer_run(RunSteerRequest::new(run_id.clone(), HostValue::Null)),
        "steer after stop",
    );
    assert_eq!(steer_error.code(), RuntimeErrorCode::RunInputRejected);
    let take_error = expect_err(
        runtime.take_run_input(&instance, &run_id),
        "take after stop",
    );
    assert_eq!(take_error.code(), RuntimeErrorCode::RunInputRejected);
    let context = context_for("lua.run.sdk", &instance, &plugin, run_id.as_str());
    let context_error = expect_err(
        runtime.take_run_input_for_context(&context),
        "context take after stop",
    );
    assert_eq!(context_error.code(), RuntimeErrorCode::RunInputRejected);

    let stopped_context = context_for(
        "lua.run.sdk.other",
        &instance,
        &other_plugin,
        run_id.as_str(),
    );
    let stopped_error: LuaHostError = expect_err(
        block_on(other_app.invoke_command("take", HostValue::Null, &stopped_context)),
        "Lua take_input naming a stopped instance",
    );
    assert_eq!(stopped_error.code(), LuaHostErrorCode::RealmClosed);

    expect_ok(block_on(runtime.stop_app(&other_instance)));
}
