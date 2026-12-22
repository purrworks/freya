//! Integration tests for the built-in `freya.default-loop` Lua plugin package.
//!
//! The tests discover the real repository package through
//! `discover_repository_packages`, assemble a launchable bundle with a test app
//! and private plugins, and drive the loop through a scripted provider. They
//! assert prompt-section assembly, guarded tool execution with model-facing
//! failures, backend hook transform/observe/intercept semantics, steer
//! consumption boundaries, approval decisions, configured limits, cancellation
//! and lifecycle revocation.

mod common;

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use freya_capabilities::ScriptedGate;
use freya_runtime::{
    discover_packages, discover_repository_packages, AppInstanceId, ApprovalDecision, CallContext,
    Cancellation, CapabilityDeclaration, CapabilityGrant, CapabilityRequest, HostValue,
    InteractionResponse, LuaPackage, PackageId, PackageKind, PackageSource, RealmLimits,
    RunSteerRequest, Runtime, RuntimeErrorCode,
};
use purr_kit::inference::Provider;
use purr_kit::inference::{
    FinishReason, GenerateResponse, Generator, ModelRef, ModelRequest, Outcome, Stream,
};
use purr_kit::message::{Content, Message, Part, Role, ToolArguments, ToolCall, ToolName};

use common::block_on;

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, label: &str) -> T {
    match result {
        Ok(value) => common::expect_ok(Ok::<T, String>(value)),
        Err(error) => panic!("{label}: {error}"),
    }
}

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

const APP_ID: &str = "freya.test.default-loop-app";
const HELPER_PLUGIN_ID: &str = "freya.test.default-loop-plugin";
const LOOP_ID: &str = "freya.default-loop";

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-default-loop-{label}-{}-{counter}",
            std::process::id()
        ));
        expect_ok(fs::create_dir_all(&path), "create test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn bundles_root() -> PathBuf {
    workspace_root().join("bundles")
}

fn expect_err<T>(
    result: Result<T, freya_runtime::RuntimeError>,
    label: &str,
) -> freya_runtime::RuntimeError {
    match result {
        Ok(_) => panic!("{label}: expected a runtime error"),
        Err(error) => error,
    }
}

fn write_package(root: &Path, directory: &str, manifest: &str, entry: &str) -> PathBuf {
    let package_root = root.join(directory);
    expect_ok(
        fs::create_dir_all(package_root.join("host")),
        "create package host",
    );
    expect_ok(
        fs::write(package_root.join("app.toml"), manifest),
        "write package manifest",
    );
    expect_ok(
        fs::write(package_root.join("host").join("init.lua"), entry),
        "write package entry",
    );
    package_root
}

fn app_manifest() -> String {
    format!(
        r#"schema = "manifest/v1"
id = "{APP_ID}"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
provide = ["app.self"]
inject = ["freya.default_loop", "test.default_loop.helpers"]
optional_inject = ["app.self"]

[execution]
instances = "single"
background = false

[metadata]
title = "Default loop test app"
description = "Fixture app for default loop integration tests"
"#
    )
}

fn plugin_manifest(extra_provide: bool) -> String {
    let provides = if extra_provide {
        "provide = [\"test.default_loop.helpers\", \"test.default_loop.extra\"]"
    } else {
        "provide = [\"test.default_loop.helpers\"]"
    };
    format!(
        r#"schema = "manifest/v1"
id = "{HELPER_PLUGIN_ID}"
kind = "plugin"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
{provides}

[execution]
background = true

[metadata]
title = "Default loop helper plugin"
description = "Fixture plugin for default loop integration tests"
"#
    )
}

const APP_SOURCE: &str = r#"
local function request_from_input(input)
    local request = {
        input = input.input or input.prompt,
        model = input.model or "scripted/model",
    }
    if input.system ~= nil then
        request.system = input.system
    end
    if input.policy ~= nil then
        request.policy = input.policy
    end
    if input.approval ~= nil then
        request.approval = input.approval
    end
    if input.prompt_context ~= nil then
        request.prompt_context = input.prompt_context
    end
    return request
end

freya.app.command("run_loop", function(input)
    return freya.services.call("freya.default_loop", {
        op = "run",
        request = request_from_input(input),
    })
end)

freya.app.command("start_loop", function(input)
    return freya.services.call("freya.default_loop", {
        op = "start",
        request = request_from_input(input),
    })
end)

freya.app.command("loop_status", function(input)
    return freya.services.call("freya.default_loop", {
        op = "status",
        loop_id = input.loop_id,
    })
end)

freya.app.command("loop_take", function(input)
    return freya.services.call("freya.default_loop", {
        op = "take",
        loop_id = input.loop_id,
    })
end)

freya.app.command("loop_cancel", function(input)
    return freya.services.call("freya.default_loop", {
        op = "cancel",
        loop_id = input.loop_id,
    })
end)

freya.app.command("call_service", function(input)
    local ok, reply = pcall(function()
        return freya.services.call(input.name, input.arguments)
    end)
    if ok then
        return { ok = true, value = reply }
    end
    return { ok = false, error = tostring(reply) }
end)

freya.context.register_service("app.self", function()
    return { ready = true }
end)
"#;

const HELPER_BASE: &str = r#"
freya.context.register_service("test.default_loop.helpers", function()
    return { ready = true }
end)
"#;

struct SequenceGenerator {
    responses: Mutex<VecDeque<GenerateResponse>>,
    requests: Mutex<Vec<ModelRequest>>,
    models: Mutex<Vec<ModelRef>>,
    gate: Option<ScriptedGate>,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl SequenceGenerator {
    fn new(
        responses: impl IntoIterator<Item = GenerateResponse>,
        gate: Option<ScriptedGate>,
        entered: Option<std::sync::mpsc::Sender<()>>,
    ) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
            models: Mutex::new(Vec::new()),
            gate,
            entered: Mutex::new(entered),
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        lock(&self.requests).clone()
    }

    fn request_count(&self) -> usize {
        lock(&self.requests).len()
    }

    async fn begin(&self, model: &ModelRef, request: ModelRequest) -> purr_kit::Result<()> {
        lock(&self.requests).push(request);
        lock(&self.models).push(model.clone());
        if let Some(entered) = lock(&self.entered).take() {
            let _ = entered.send(());
        }
        if let Some(gate) = &self.gate {
            gate.wait().await;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Generator for SequenceGenerator {
    async fn generate(
        &self,
        model: &ModelRef,
        request: ModelRequest,
    ) -> purr_kit::Result<GenerateResponse> {
        self.begin(model, request).await?;
        let mut responses = lock(&self.responses);
        if responses.len() > 1 {
            Ok(responses
                .pop_front()
                .unwrap_or_else(|| panic!("responses has at least two entries")))
        } else {
            Ok(responses
                .front()
                .cloned()
                .unwrap_or_else(|| panic!("the sequence generator must have a response")))
        }
    }

    async fn generate_stream(
        &self,
        _model: &ModelRef,
        _request: ModelRequest,
    ) -> purr_kit::Result<Box<dyn Stream>> {
        Err(purr_kit::Error::unsupported(
            "the sequence test generator is not streaming",
        ))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn model_ref() -> ModelRef {
    expect_ok(ModelRef::new("scripted/model"), "valid model ref")
}

fn text_response(text: &str) -> GenerateResponse {
    GenerateResponse {
        model: model_ref(),
        message: Message::assistant(text),
        finish: FinishReason::Stop,
        outcome: Outcome::default(),
        warnings: Vec::new(),
    }
}

fn tool_call_response(text: &str, calls: &[(&str, &str, &str)]) -> GenerateResponse {
    let parts: Vec<Part> = calls
        .iter()
        .map(|(id, name, arguments)| {
            let name = expect_ok(ToolName::new(*name), "valid tool name");
            let arguments = expect_ok(ToolArguments::new(arguments), "valid tool arguments");
            Part::ToolCall {
                call: ToolCall {
                    id: (*id).to_owned(),
                    name,
                    arguments,
                },
            }
        })
        .collect();
    let mut content_parts = Vec::new();
    if !text.is_empty() {
        content_parts.push(Part::Text {
            text: text.to_owned(),
        });
    }
    content_parts.extend(parts);
    GenerateResponse {
        model: model_ref(),
        message: Message {
            role: Role::Assistant,
            content: Content::new(content_parts),
            metadata: None,
        },
        finish: FinishReason::ToolCalls,
        outcome: Outcome::default(),
        warnings: Vec::new(),
    }
}

fn runtime_with(generator: Arc<SequenceGenerator>) -> Runtime {
    let provider = Provider::new(Arc::clone(&generator) as Arc<dyn Generator>);
    Runtime::new(provider)
}

fn runtime_with_lua_limits(generator: Arc<SequenceGenerator>, limits: RealmLimits) -> Runtime {
    let provider = Provider::new(Arc::clone(&generator) as Arc<dyn Generator>);
    expect_ok(
        Runtime::with_lua_limits(provider, limits),
        "Runtime::with_lua_limits",
    )
}

fn grant_tool_call(runtime: &Runtime, instance: &AppInstanceId, plugin: &str) {
    let _subject = expect_ok(
        runtime.declare_plugin_capabilities(
            instance,
            plugin,
            CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
        ),
        "declare tool capability",
    );
    let _grants = expect_ok(
        runtime.approve_plugin_capabilities(instance, plugin, [CapabilityGrant::ToolCall]),
        "approve tool capability",
    );
}

fn start_bundle(runtime: &Runtime, root: &Path) -> AppInstanceId {
    let discovered = expect_ok(
        discover_packages(&[bundles_root(), root.to_path_buf()]),
        "discover repository bundle packages",
    );
    let bundle = expect_ok(
        discovered.assemble_bundle(&expect_ok(PackageId::new(APP_ID), "app id")),
        "assemble default loop bundle",
    );
    assert!(
        bundle
            .plugins()
            .iter()
            .any(|plugin| plugin.id().as_str() == LOOP_ID),
        "the bundle must include the built-in default loop plugin"
    );
    let (app, plugins) = bundle.launch_packages();
    expect_ok(
        block_on(runtime.start_app(app, plugins)),
        "start bundle app",
    )
}

fn setup(runtime: &Runtime, label: &str, plugin_source: &str) -> (TestDirectory, AppInstanceId) {
    let directory = TestDirectory::new(label);
    let root = directory.path().join("packages");
    write_package(&root, "app", &app_manifest(), APP_SOURCE);
    write_package(
        &root,
        "helper",
        &plugin_manifest(false),
        &format!("{HELPER_BASE}\n{plugin_source}"),
    );
    let instance = start_bundle(runtime, &root);
    (directory, instance)
}

fn loop_request(input: &str) -> HostValue {
    HostValue::map([
        ("input".to_owned(), HostValue::String(input.to_owned())),
        (
            "model".to_owned(),
            HostValue::String("scripted/model".to_owned()),
        ),
    ])
}

fn run_loop_direct(runtime: &Runtime, instance: &AppInstanceId, request: HostValue) -> HostValue {
    let arguments = HostValue::map([
        ("op".to_owned(), HostValue::String("run".to_owned())),
        ("request".to_owned(), request),
    ]);
    expect_ok(
        block_on(runtime.call_service(instance, "freya.default_loop", arguments)),
        "call default loop service",
    )
}

#[test]
fn discovered_builtin_package_is_a_plugin_providing_the_loop_service() {
    let discovered = expect_ok(
        discover_repository_packages(&workspace_root()),
        "discover repository packages",
    );
    let package = discovered
        .get(&expect_ok(PackageId::new(LOOP_ID), "built-in id"))
        .unwrap_or_else(|| panic!("the built-in default-loop package must be discovered"));
    assert_eq!(package.kind(), PackageKind::Plugin);
    assert_eq!(package.launcher_title(), "Freya default loop");
    assert_eq!(
        package
            .entry()
            .as_path()
            .file_name()
            .and_then(|name| name.to_str()),
        Some("init.lua")
    );
    assert!(package
        .lua_package()
        .provides()
        .iter()
        .any(|service| service.as_str() == "freya.default_loop"));
}

#[test]
fn loop_assembles_prompt_sections_in_deterministic_order_and_returns_a_bounded_result() {
    let generator = Arc::new(SequenceGenerator::new(
        [text_response("direct answer")],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let plugin_source = r#"
freya.prompt.register({ id = "test.zeta", priority = 10 }, function(context)
    return "Z:" .. context.input
end)
freya.prompt.register({ id = "test.alpha", priority = -5 }, function(context)
    return "A:" .. context.input
end)
"#;
    let (_directory, instance) = setup(&runtime, "prompt", plugin_source);
    let outcome = expect_ok(
        block_on(runtime.run(&instance, "run_loop", loop_request("hello"))),
        "run sync loop",
    );
    let response = outcome.value();
    assert_eq!(response.get("ok"), Some(&HostValue::Bool(true)));
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        result.get("stop_reason"),
        Some(&HostValue::String("completed".to_owned()))
    );
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("direct answer".to_owned()))
    );
    assert_eq!(result.get("turns"), Some(&HostValue::Integer(1)));
    assert_eq!(result.get("tool_calls"), Some(&HostValue::Integer(0)));
    let requests = generator.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.len(), 2);
    assert_eq!(
        requests[0].messages[0],
        Message::system("A:hello\n\nZ:hello")
    );
    let prompt = requests[0].messages[1].content.as_text();
    assert!(prompt.contains("user: hello"), "prompt: {prompt}");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn loop_executes_tool_calls_through_the_guarded_registry_and_continues() {
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response(
                "calling tool",
                &[("call_1", "echo", "{\"text\":\"from model\"}")],
            ),
            text_response("tool finished"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let plugin_source = r#"
freya.tools.register({
    name = "echo",
    description = "Echo the text field",
    input_schema = {
        type = "object",
        properties = { text = { type = "string" } },
        required = { "text" }
    }
}, function(args)
    return { echoed = args.text }
end)
"#;
    let (_directory, instance) = setup(&runtime, "tool", plugin_source);
    grant_tool_call(&runtime, &instance, APP_ID);
    let outcome = expect_ok(
        block_on(runtime.run(&instance, "run_loop", loop_request("use tool"))),
        "run tool loop",
    );
    let response = outcome.value();
    assert_eq!(response.get("ok"), Some(&HostValue::Bool(true)));
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(result.get("turns"), Some(&HostValue::Integer(2)));
    assert_eq!(result.get("tool_calls"), Some(&HostValue::Integer(1)));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("tool finished".to_owned()))
    );
    let requests = generator.requests();
    assert_eq!(requests.len(), 2);
    let second_prompt = requests[1]
        .messages
        .last()
        .unwrap_or_else(|| panic!("the second request carries a prompt"))
        .content
        .as_text();
    assert!(
        second_prompt.contains("echoed"),
        "the tool result must be fed back to the model: {second_prompt}"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn tool_failures_are_model_facing_and_the_loop_recovers() {
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("", &[("call_unknown", "missing", "{}")]),
            tool_call_response("", &[("call_invalid", "echo", "{\"wrong\":\"value\"}")]),
            tool_call_response("", &[("call_big", "big", "{}")]),
            text_response("recovered after failures"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let plugin_source = r#"
freya.tools.register({
    name = "echo",
    description = "Echo text",
    input_schema = {
        type = "object",
        properties = { text = { type = "string" } },
        required = { "text" }
    }
}, function(args)
    return { echoed = args.text }
end)
freya.tools.register({
    name = "big",
    description = "Return a large result",
    input_schema = { type = "object", properties = {} }
}, function()
    return { data = string.rep("x", 256) }
end)
"#;
    let (_directory, instance) = setup(&runtime, "tool-failures", plugin_source);
    grant_tool_call(&runtime, &instance, APP_ID);
    let policy = HostValue::map([
        ("max_tool_calls".to_owned(), HostValue::Integer(10)),
        ("max_tool_result_bytes".to_owned(), HostValue::Integer(64)),
    ]);
    let request = HostValue::map([
        (
            "input".to_owned(),
            HostValue::String("try tools".to_owned()),
        ),
        (
            "model".to_owned(),
            HostValue::String("scripted/model".to_owned()),
        ),
        ("policy".to_owned(), policy),
    ]);
    let response = run_loop_direct(&runtime, &instance, request);
    assert_eq!(response.get("ok"), Some(&HostValue::Bool(true)));
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(result.get("turns"), Some(&HostValue::Integer(4)));
    assert_eq!(result.get("tool_calls"), Some(&HostValue::Integer(3)));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("recovered after failures".to_owned()))
    );
    let messages = result
        .get("messages")
        .and_then(host_array)
        .unwrap_or_else(|| panic!("result messages array"));
    let contents: Vec<String> = messages
        .iter()
        .filter(|message| message.get("role") == Some(&HostValue::String("tool".to_owned())))
        .filter_map(|message| message.get("content").and_then(HostValue::as_str))
        .map(str::to_owned)
        .collect();
    assert_eq!(contents.len(), 3);
    assert!(contents[0].contains("TOOL_NOT_FOUND"), "{}", contents[0]);
    assert!(
        contents[1].contains("TOOL_INVALID_ARGUMENTS"),
        "{}",
        contents[1]
    );
    assert!(
        contents[2].contains("LOOP_TOOL_RESULT_TOO_LARGE"),
        "{}",
        contents[2]
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn missing_tool_grant_is_reported_to_the_model_without_running_the_tool() {
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("", &[("call_1", "echo", "{\"text\":\"hi\"}")]),
            text_response("after denial"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let plugin_source = r#"
freya.tools.register({
    name = "echo",
    description = "Echo text",
    input_schema = {
        type = "object",
        properties = { text = { type = "string" } },
        required = { "text" }
    }
}, function(args)
    return { echoed = args.text }
end)
"#;
    let (_directory, instance) = setup(&runtime, "tool-denied", plugin_source);
    let response = run_loop_direct(&runtime, &instance, loop_request("use tool"));
    assert_eq!(response.get("ok"), Some(&HostValue::Bool(true)));
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("after denial".to_owned()))
    );
    let messages = result
        .get("messages")
        .and_then(host_array)
        .unwrap_or_else(|| panic!("result messages array"));
    let tool_content = messages
        .iter()
        .find(|message| message.get("role") == Some(&HostValue::String("tool".to_owned())))
        .and_then(|message| message.get("content"))
        .and_then(HostValue::as_str)
        .unwrap_or_default();
    assert!(
        tool_content.contains("CAPABILITY") || tool_content.contains("TOOL_DENIED"),
        "guard denial must be preserved for the model: {tool_content}"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

fn host_array(value: &HostValue) -> Option<&[HostValue]> {
    match value {
        HostValue::Array(items) => Some(items),
        _ => None,
    }
}

fn host_string(value: &HostValue, key: &str) -> String {
    value
        .get(key)
        .and_then(HostValue::as_str)
        .unwrap_or_else(|| panic!("missing string field `{key}` in {value:?}"))
        .to_owned()
}

#[test]
fn backend_hooks_transform_observe_and_intercept_with_deterministic_order() {
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("", &[("call_blocked", "blocked", "{}")]),
            text_response("after hook"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let low_source = r#"
freya.context.register_service("test.default_loop.helpers", function()
    return { ready = true }
end)
freya.tools.register({
    name = "blocked",
    description = "Would report if it ran",
    input_schema = { type = "object", properties = {} }
}, function()
    return { ran = true }
end)
freya.hooks.register({ name = "freya.default_loop.before_model", mode = "transform", priority = -5 }, function(event)
    local payload = event.payload
    payload.prompt = payload.prompt .. " [low]"
    return payload
end)
freya.hooks.register({ name = "freya.default_loop.after_model", mode = "observe" }, function()
    error("observe model failure")
end)
freya.hooks.register({ name = "freya.default_loop.before_tool", mode = "intercept" }, function(event)
    if event.payload.tool == "blocked" then
        return {
            stop = true,
            payload = { action = "deny", code = "BLOCKED", message = "blocked by hook" }
        }
    end
    return { stop = false }
end)
"#;
    let high_source = r#"
freya.context.register_service("test.default_loop.second", function()
    return { ready = true }
end)
freya.hooks.register({ name = "freya.default_loop.before_model", mode = "transform", priority = 5 }, function(event)
    local payload = event.payload
    payload.prompt = payload.prompt .. " [high]"
    return payload
end)
"#;
    let directory = TestDirectory::new("hooks");
    let root = directory.path().join("packages");
    let manifest = app_manifest().replace(
        "inject = [\"freya.default_loop\", \"test.default_loop.helpers\"]",
        "inject = [\"freya.default_loop\", \"test.default_loop.helpers\", \"test.default_loop.second\"]",
    );
    write_package(&root, "app", &manifest, APP_SOURCE);
    write_package(&root, "helper", &plugin_manifest(false), low_source);
    let second_manifest = plugin_manifest(false)
        .replace(
            "id = \"freya.test.default-loop-plugin\"",
            "id = \"freya.test.default-loop-plugin-b\"",
        )
        .replace(
            "provide = [\"test.default_loop.helpers\"]",
            "provide = [\"test.default_loop.second\"]",
        );
    write_package(&root, "helper-b", &second_manifest, high_source);
    let instance = start_bundle(&runtime, &root);
    grant_tool_call(&runtime, &instance, APP_ID);
    let response = run_loop_direct(&runtime, &instance, loop_request("hook test"));
    assert_eq!(response.get("ok"), Some(&HostValue::Bool(true)));
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("after hook".to_owned()))
    );
    assert_eq!(result.get("turns"), Some(&HostValue::Integer(2)));
    assert_eq!(result.get("tool_calls"), Some(&HostValue::Integer(1)));
    assert_eq!(
        result.get("hook_failures"),
        Some(&HostValue::Integer(2)),
        "both observe failures are collected without stopping the loop"
    );
    let requests = generator.requests();
    assert_eq!(requests.len(), 2);
    let first_prompt = requests[0]
        .messages
        .last()
        .unwrap_or_else(|| panic!("prompt message"))
        .content
        .as_text();
    let low = first_prompt
        .find("[low]")
        .unwrap_or_else(|| panic!("low transform applied"));
    let high = first_prompt
        .find("[high]")
        .unwrap_or_else(|| panic!("high transform applied"));
    assert!(
        low < high,
        "hook order must follow priority: {first_prompt}"
    );
    let messages = result
        .get("messages")
        .and_then(host_array)
        .unwrap_or_else(|| panic!("result messages array"));
    let tool_content = messages
        .iter()
        .find(|message| message.get("role") == Some(&HostValue::String("tool".to_owned())))
        .and_then(|message| message.get("content"))
        .and_then(HostValue::as_str)
        .unwrap_or_default();
    assert!(tool_content.contains("BLOCKED"), "{tool_content}");
    assert!(
        !tool_content.contains("ran"),
        "the intercepted tool must not execute: {tool_content}"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn hook_transform_failure_stops_the_loop_with_a_structured_error() {
    let generator = Arc::new(SequenceGenerator::new(
        [text_response("unreachable")],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let plugin_source = r#"
freya.hooks.register({ name = "freya.default_loop.before_model", mode = "transform" }, function()
    error("transform exploded")
end)
"#;
    let (_directory, instance) = setup(&runtime, "hook-failure", plugin_source);
    let response = run_loop_direct(&runtime, &instance, loop_request("hook failure"));
    assert_eq!(response.get("ok"), Some(&HostValue::Bool(true)));
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(
        result.get("stop_reason"),
        Some(&HostValue::String("error".to_owned()))
    );
    let error = result
        .get("error")
        .unwrap_or_else(|| panic!("structured loop error"));
    assert_eq!(host_string(error, "code"), "LOOP_HOOK_FAILED");
    assert!(
        host_string(error, "message").contains("transform exploded"),
        "the original hook failure must be preserved: {error:?}"
    );
    assert_eq!(generator.request_count(), 0);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn steer_input_is_consumed_at_the_loop_boundary_and_fed_to_the_model() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("", &[("call_1", "echo", "{\"text\":\"first\"}")]),
            text_response("steered answer"),
        ],
        Some(gate.clone()),
        Some(entered_tx),
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let plugin_source = r#"
freya.tools.register({
    name = "echo",
    description = "Echo text",
    input_schema = {
        type = "object",
        properties = { text = { type = "string" } },
        required = { "text" }
    }
}, function(args)
    return { echoed = args.text }
end)
"#;
    let (_directory, instance) = setup(&runtime, "steer", plugin_source);
    grant_tool_call(&runtime, &instance, APP_ID);
    let handle = expect_ok(
        runtime.start_run(&instance, "run_loop", loop_request("start")),
        "start loop run",
    );
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the generator was not entered: {error}"),
    }
    let _receipt = expect_ok(
        runtime.steer_run(RunSteerRequest::new(
            handle.id().clone(),
            HostValue::String("focus on tests".to_owned()),
        )),
        "queue steer input",
    );
    gate.open();
    let outcome = expect_ok(block_on(handle.wait()), "wait loop run");
    let response = outcome.value();
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("steered answer".to_owned()))
    );
    assert_eq!(result.get("turns"), Some(&HostValue::Integer(2)));
    let requests = generator.requests();
    assert_eq!(requests.len(), 2);
    let second_prompt = requests[1]
        .messages
        .last()
        .unwrap_or_else(|| panic!("prompt message"))
        .content
        .as_text();
    assert!(
        second_prompt.contains("user: focus on tests"),
        "steer input must be appended before the next model call: {second_prompt}"
    );
    let messages = result
        .get("messages")
        .and_then(host_array)
        .unwrap_or_else(|| panic!("result messages array"));
    let user_messages: Vec<String> = messages
        .iter()
        .filter(|message| message.get("role") == Some(&HostValue::String("user".to_owned())))
        .filter_map(|message| message.get("text").and_then(HostValue::as_str))
        .map(str::to_owned)
        .collect();
    assert_eq!(user_messages, vec!["start", "focus on tests"]);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

fn loop_service_call(
    runtime: &Runtime,
    instance: &AppInstanceId,
    arguments: HostValue,
) -> HostValue {
    expect_ok(
        block_on(runtime.call_service(instance, "freya.default_loop", arguments)),
        "call default loop service",
    )
}

fn start_async_request(runtime: &Runtime, instance: &AppInstanceId, request: HostValue) -> String {
    let arguments = HostValue::map([
        ("op".to_owned(), HostValue::String("start".to_owned())),
        ("request".to_owned(), request),
    ]);
    let reply = loop_service_call(runtime, instance, arguments);
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
    host_string(&reply, "loop_id")
}

fn approval_request(input: &str, approval: HostValue) -> HostValue {
    HostValue::map([
        ("input".to_owned(), HostValue::String(input.to_owned())),
        (
            "model".to_owned(),
            HostValue::String("scripted/model".to_owned()),
        ),
        ("approval".to_owned(), approval),
    ])
}

fn wait_for_pending_token(
    runtime: &Runtime,
    instance: &AppInstanceId,
    label: &str,
) -> freya_runtime::InteractionToken {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = expect_ok(
            runtime.pending_interaction_snapshot(instance),
            "pending interaction snapshot",
        );
        if let Some(pending) = snapshot.interactions().first() {
            return pending.token();
        }
        if Instant::now() >= deadline {
            panic!("{label}: the loop approval request never became pending");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn take_loop_until_terminal(
    runtime: &Runtime,
    instance: &AppInstanceId,
    loop_id: &str,
    label: &str,
) -> HostValue {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let arguments = HostValue::map([
            ("op".to_owned(), HostValue::String("take".to_owned())),
            ("loop_id".to_owned(), HostValue::String(loop_id.to_owned())),
        ]);
        let reply = loop_service_call(runtime, instance, arguments);
        assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
        let state = host_string(&reply, "state");
        if state != "running" {
            return reply;
        }
        if Instant::now() >= deadline {
            panic!("{label}: the loop did not reach a terminal state");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn echo_tool_plugin_source() -> &'static str {
    r#"
freya.tools.register({
    name = "echo",
    description = "Echo text",
    input_schema = {
        type = "object",
        properties = { text = { type = "string" } },
        required = { "text" }
    }
}, function(args)
    return { echoed = args.text }
end)
"#
}

fn test_tool_message_contents(result: &HostValue) -> Vec<String> {
    result
        .get("messages")
        .and_then(host_array)
        .unwrap_or_else(|| panic!("result messages array"))
        .iter()
        .filter(|message| message.get("role") == Some(&HostValue::String("tool".to_owned())))
        .filter_map(|message| message.get("content").and_then(HostValue::as_str))
        .map(str::to_owned)
        .collect()
}

#[test]
fn approval_approve_deny_and_cancel_decisions_are_explicit() {
    // Approve executes the tool and resumes the loop.
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("", &[("call_1", "echo", "{\"text\":\"approved\"}")]),
            text_response("approved final"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let (_directory, instance) = setup(&runtime, "approval-approve", echo_tool_plugin_source());
    grant_tool_call(&runtime, &instance, APP_ID);
    let approval = HostValue::map([(
        "tool_names".to_owned(),
        HostValue::Array(vec![HostValue::String("echo".to_owned())]),
    )]);
    let loop_id = start_async_request(
        &runtime,
        &instance,
        approval_request("approve tool", approval),
    );
    let token = wait_for_pending_token(&runtime, &instance, "approve");
    let snapshot = expect_ok(
        runtime.pending_interaction_snapshot(&instance),
        "pending details",
    );
    let pending = snapshot
        .interactions()
        .first()
        .unwrap_or_else(|| panic!("pending interaction"));
    assert!(pending.title().contains("Approve tool call: echo"));
    assert_eq!(
        pending.payload().get("tool"),
        Some(&HostValue::String("echo".to_owned()))
    );
    expect_ok(
        runtime.resolve_interaction(
            &instance,
            InteractionResponse::new(
                token,
                ApprovalDecision::Approve,
                HostValue::map([("note".to_owned(), HostValue::String("ok".to_owned()))]),
            ),
        ),
        "approve interaction",
    );
    let reply = take_loop_until_terminal(&runtime, &instance, &loop_id, "approve");
    assert_eq!(host_string(&reply, "state"), "completed");
    let result = reply.get("result").unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("approved final".to_owned()))
    );
    let contents = test_tool_message_contents(result);
    assert_eq!(contents.len(), 1);
    assert!(contents[0].contains("approved"), "{}", contents[0]);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop approve app");

    // Deny does not execute the tool and reports a model-facing error.
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("", &[("call_1", "echo", "{\"text\":\"denied\"}")]),
            text_response("denied final"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let (_directory, instance) = setup(&runtime, "approval-deny", echo_tool_plugin_source());
    grant_tool_call(&runtime, &instance, APP_ID);
    let loop_id = start_async_request(
        &runtime,
        &instance,
        approval_request("deny tool", HostValue::String("always".to_owned())),
    );
    let token = wait_for_pending_token(&runtime, &instance, "deny");
    expect_ok(
        runtime.resolve_interaction(
            &instance,
            InteractionResponse::new(token, ApprovalDecision::Deny, HostValue::Null),
        ),
        "deny interaction",
    );
    let reply = take_loop_until_terminal(&runtime, &instance, &loop_id, "deny");
    assert_eq!(host_string(&reply, "state"), "completed");
    let result = reply.get("result").unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("denied final".to_owned()))
    );
    let contents = test_tool_message_contents(result);
    assert!(contents[0].contains("TOOL_DENIED"), "{}", contents[0]);
    assert!(!contents[0].contains("echoed"), "{}", contents[0]);
    assert_eq!(generator.request_count(), 2);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop deny app");

    // Cancel stops the loop before the tool runs.
    let generator = Arc::new(SequenceGenerator::new(
        [tool_call_response(
            "",
            &[("call_1", "echo", "{\"text\":\"cancelled\"}")],
        )],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let (_directory, instance) = setup(&runtime, "approval-cancel", echo_tool_plugin_source());
    grant_tool_call(&runtime, &instance, APP_ID);
    let loop_id = start_async_request(
        &runtime,
        &instance,
        approval_request("cancel tool", HostValue::String("always".to_owned())),
    );
    let token = wait_for_pending_token(&runtime, &instance, "cancel");
    expect_ok(
        runtime.resolve_interaction(
            &instance,
            InteractionResponse::new(token, ApprovalDecision::Cancel, HostValue::Null),
        ),
        "cancel interaction",
    );
    let reply = take_loop_until_terminal(&runtime, &instance, &loop_id, "cancel");
    assert_eq!(host_string(&reply, "state"), "completed");
    let result = reply.get("result").unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(
        result.get("stop_reason"),
        Some(&HostValue::String("approval_cancelled".to_owned()))
    );
    let error = result.get("error").unwrap_or_else(|| panic!("loop error"));
    assert_eq!(host_string(error, "code"), "LOOP_APPROVAL_CANCELLED");
    assert_eq!(generator.request_count(), 1);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop cancel app");
}

#[test]
fn stopping_during_approval_revokes_the_instance_and_pending_request() {
    let generator = Arc::new(SequenceGenerator::new(
        [tool_call_response(
            "",
            &[("call_1", "echo", "{\"text\":\"stop\"}")],
        )],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let (_directory, instance) = setup(&runtime, "approval-stop", echo_tool_plugin_source());
    grant_tool_call(&runtime, &instance, APP_ID);
    let _loop_id = start_async_request(
        &runtime,
        &instance,
        approval_request("stop tool", HostValue::String("always".to_owned())),
    );
    let _token = wait_for_pending_token(&runtime, &instance, "stop");
    let report = expect_ok(
        block_on(runtime.stop_app(&instance)),
        "stop during approval",
    );
    assert!(report.scope_closed());
    let pending = expect_err(
        runtime.pending_interaction_snapshot(&instance),
        "pending snapshot after stop",
    );
    assert_eq!(pending.code(), RuntimeErrorCode::InstanceNotFound);
    let arguments = HostValue::map([
        ("op".to_owned(), HostValue::String("status".to_owned())),
        (
            "loop_id".to_owned(),
            HostValue::String("freya.default_loop.1".to_owned()),
        ),
    ]);
    let error = expect_err(
        block_on(runtime.call_service(&instance, "freya.default_loop", arguments)),
        "loop service after stop",
    );
    assert_eq!(error.code(), RuntimeErrorCode::InstanceNotFound);
}

#[test]
fn malformed_and_oversized_loop_requests_fail_structurally() {
    let runtime = Runtime::without_provider();
    let (_directory, instance) = setup(&runtime, "malformed", "");
    let cases: Vec<(&str, HostValue, &str)> = vec![
        (
            "arguments not a table",
            HostValue::String("bad".to_owned()),
            "LOOP_INVALID_REQUEST",
        ),
        (
            "unknown operation",
            HostValue::map([("op".to_owned(), HostValue::String("explode".to_owned()))]),
            "LOOP_INVALID_REQUEST",
        ),
        (
            "status without loop id",
            HostValue::map([("op".to_owned(), HostValue::String("status".to_owned()))]),
            "LOOP_INVALID_REQUEST",
        ),
        (
            "oversized input",
            HostValue::map([
                ("op".to_owned(), HostValue::String("run".to_owned())),
                (
                    "request".to_owned(),
                    HostValue::map([
                        ("input".to_owned(), HostValue::String("x".repeat(16385))),
                        (
                            "model".to_owned(),
                            HostValue::String("scripted/model".to_owned()),
                        ),
                    ]),
                ),
            ]),
            "LOOP_INVALID_REQUEST",
        ),
        (
            "unknown request field",
            HostValue::map([
                ("op".to_owned(), HostValue::String("run".to_owned())),
                (
                    "request".to_owned(),
                    HostValue::map([
                        ("input".to_owned(), HostValue::String("hi".to_owned())),
                        (
                            "model".to_owned(),
                            HostValue::String("scripted/model".to_owned()),
                        ),
                        ("extra".to_owned(), HostValue::Bool(true)),
                    ]),
                ),
            ]),
            "LOOP_INVALID_REQUEST",
        ),
        (
            "policy out of range",
            HostValue::map([
                ("op".to_owned(), HostValue::String("run".to_owned())),
                (
                    "request".to_owned(),
                    HostValue::map([
                        ("input".to_owned(), HostValue::String("hi".to_owned())),
                        (
                            "model".to_owned(),
                            HostValue::String("scripted/model".to_owned()),
                        ),
                        (
                            "policy".to_owned(),
                            HostValue::map([("max_turns".to_owned(), HostValue::Integer(0))]),
                        ),
                    ]),
                ),
            ]),
            "LOOP_INVALID_REQUEST",
        ),
        (
            "bad approval table",
            HostValue::map([
                ("op".to_owned(), HostValue::String("start".to_owned())),
                (
                    "request".to_owned(),
                    HostValue::map([
                        ("input".to_owned(), HostValue::String("hi".to_owned())),
                        (
                            "model".to_owned(),
                            HostValue::String("scripted/model".to_owned()),
                        ),
                        (
                            "approval".to_owned(),
                            HostValue::map([("tool_names".to_owned(), HostValue::Array(vec![]))]),
                        ),
                    ]),
                ),
            ]),
            "LOOP_INVALID_REQUEST",
        ),
        (
            "sync approval unsupported",
            HostValue::map([
                ("op".to_owned(), HostValue::String("run".to_owned())),
                (
                    "request".to_owned(),
                    HostValue::map([
                        ("input".to_owned(), HostValue::String("hi".to_owned())),
                        (
                            "model".to_owned(),
                            HostValue::String("scripted/model".to_owned()),
                        ),
                        (
                            "approval".to_owned(),
                            HostValue::String("always".to_owned()),
                        ),
                    ]),
                ),
            ]),
            "LOOP_APPROVAL_UNSUPPORTED",
        ),
    ];
    for (label, arguments, expected_code) in cases {
        let reply = loop_service_call(&runtime, &instance, arguments);
        assert_eq!(
            reply.get("ok"),
            Some(&HostValue::Bool(false)),
            "{label}: {reply:?}"
        );
        let error = reply
            .get("error")
            .unwrap_or_else(|| panic!("structured service error"));
        assert_eq!(host_string(error, "code"), expected_code, "{label}");
        assert!(
            !host_string(error, "message").is_empty(),
            "{label}: empty error message"
        );
    }
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn model_failure_is_a_structured_loop_error() {
    let runtime = Runtime::without_provider();
    let (_directory, instance) = setup(&runtime, "no-provider", "");
    let response = run_loop_direct(&runtime, &instance, loop_request("hello"));
    assert_eq!(response.get("ok"), Some(&HostValue::Bool(true)));
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(
        result.get("stop_reason"),
        Some(&HostValue::String("error".to_owned()))
    );
    let error = result.get("error").unwrap_or_else(|| panic!("loop error"));
    assert_eq!(host_string(error, "code"), "LOOP_MODEL_FAILED");
    assert!(
        host_string(error, "message").contains("model provider failed"),
        "provider failure detail must be preserved: {error:?}"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn configured_turn_message_tool_and_byte_limits_stop_with_stable_codes() {
    // Turn limit.
    let generator = Arc::new(SequenceGenerator::new(
        [tool_call_response(
            "",
            &[("call_1", "echo", "{\"text\":\"a\"}")],
        )],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let (_directory, instance) = setup(&runtime, "limit-turns", echo_tool_plugin_source());
    grant_tool_call(&runtime, &instance, APP_ID);
    let request = HostValue::map([
        (
            "input".to_owned(),
            HostValue::String("turn limit".to_owned()),
        ),
        (
            "model".to_owned(),
            HostValue::String("scripted/model".to_owned()),
        ),
        (
            "policy".to_owned(),
            HostValue::map([("max_turns".to_owned(), HostValue::Integer(2))]),
        ),
    ]);
    let response = run_loop_direct(&runtime, &instance, request);
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("turn limit result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(
        result.get("stop_reason"),
        Some(&HostValue::String("max_turns".to_owned()))
    );
    assert_eq!(
        host_string(
            result.get("error").unwrap_or_else(|| panic!("error")),
            "code"
        ),
        "LOOP_MAX_TURNS"
    );
    assert_eq!(result.get("turns"), Some(&HostValue::Integer(2)));
    assert_eq!(result.get("tool_calls"), Some(&HostValue::Integer(2)));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop turn app");

    // Tool call limit.
    let generator = Arc::new(SequenceGenerator::new(
        [tool_call_response(
            "",
            &[("call_1", "echo", "{\"text\":\"a\"}")],
        )],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let (_directory, instance) = setup(&runtime, "limit-tools", echo_tool_plugin_source());
    grant_tool_call(&runtime, &instance, APP_ID);
    let request = HostValue::map([
        (
            "input".to_owned(),
            HostValue::String("tool limit".to_owned()),
        ),
        (
            "model".to_owned(),
            HostValue::String("scripted/model".to_owned()),
        ),
        (
            "policy".to_owned(),
            HostValue::map([("max_tool_calls".to_owned(), HostValue::Integer(1))]),
        ),
    ]);
    let response = run_loop_direct(&runtime, &instance, request);
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("tool limit result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(
        result.get("stop_reason"),
        Some(&HostValue::String("max_tool_calls".to_owned()))
    );
    assert_eq!(
        host_string(
            result.get("error").unwrap_or_else(|| panic!("error")),
            "code"
        ),
        "LOOP_MAX_TOOL_CALLS"
    );
    assert_eq!(result.get("tool_calls"), Some(&HostValue::Integer(1)));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop tool app");

    // Message limit.
    let generator = Arc::new(SequenceGenerator::new(
        [tool_call_response(
            "",
            &[("call_1", "echo", "{\"text\":\"a\"}")],
        )],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let (_directory, instance) = setup(&runtime, "limit-messages", echo_tool_plugin_source());
    grant_tool_call(&runtime, &instance, APP_ID);
    let request = HostValue::map([
        (
            "input".to_owned(),
            HostValue::String("message limit".to_owned()),
        ),
        (
            "model".to_owned(),
            HostValue::String("scripted/model".to_owned()),
        ),
        (
            "policy".to_owned(),
            HostValue::map([("max_messages".to_owned(), HostValue::Integer(2))]),
        ),
    ]);
    let response = run_loop_direct(&runtime, &instance, request);
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("message limit result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(
        result.get("stop_reason"),
        Some(&HostValue::String("max_messages".to_owned()))
    );
    assert_eq!(
        host_string(
            result.get("error").unwrap_or_else(|| panic!("error")),
            "code"
        ),
        "LOOP_MAX_MESSAGES"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop message app");

    // Byte limit.
    let long_text = "y".repeat(2000);
    let generator = Arc::new(SequenceGenerator::new(
        [text_response(&long_text)],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let (_directory, instance) = setup(&runtime, "limit-bytes", "");
    let request = HostValue::map([
        (
            "input".to_owned(),
            HostValue::String("byte limit".to_owned()),
        ),
        (
            "model".to_owned(),
            HostValue::String("scripted/model".to_owned()),
        ),
        (
            "policy".to_owned(),
            HostValue::map([("max_total_bytes".to_owned(), HostValue::Integer(1024))]),
        ),
    ]);
    let response = run_loop_direct(&runtime, &instance, request);
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("byte limit result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(
        result.get("stop_reason"),
        Some(&HostValue::String("max_bytes".to_owned()))
    );
    assert_eq!(
        host_string(
            result.get("error").unwrap_or_else(|| panic!("error")),
            "code"
        ),
        "LOOP_MAX_BYTES"
    );
    assert_eq!(result.get("turns"), Some(&HostValue::Integer(1)));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop byte app");
}

#[test]
fn lua_service_seam_rejects_undeclared_and_self_realm_calls() {
    let runtime = Runtime::without_provider();
    let directory = TestDirectory::new("service-seam");
    let root = directory.path().join("packages");
    write_package(&root, "app", &app_manifest(), APP_SOURCE);
    let plugin_source = format!(
        "{HELPER_BASE}\n{}\nfreya.context.register_service(\"test.default_loop.extra\", function() return {{ extra = true }} end)",
        echo_tool_plugin_source()
    );
    write_package(&root, "helper", &plugin_manifest(true), &plugin_source);
    let instance = start_bundle(&runtime, &root);
    let undeclared = expect_ok(
        block_on(runtime.run(
            &instance,
            "call_service",
            HostValue::map([
                (
                    "name".to_owned(),
                    HostValue::String("test.default_loop.extra".to_owned()),
                ),
                ("arguments".to_owned(), HostValue::Null),
            ]),
        )),
        "undeclared service call",
    );
    assert_eq!(
        undeclared.value().get("ok"),
        Some(&HostValue::Bool(false)),
        "{:?}",
        undeclared.value()
    );
    let error = undeclared
        .value()
        .get("error")
        .and_then(HostValue::as_str)
        .unwrap_or_default();
    assert!(error.contains("SERVICE_REJECTED"), "{error}");
    assert!(error.contains("does not declare a dependency"), "{error}");

    let self_call = expect_ok(
        block_on(runtime.run(
            &instance,
            "call_service",
            HostValue::map([
                ("name".to_owned(), HostValue::String("app.self".to_owned())),
                ("arguments".to_owned(), HostValue::Null),
            ]),
        )),
        "self realm service call",
    );
    assert_eq!(
        self_call.value().get("ok"),
        Some(&HostValue::Bool(false)),
        "{:?}",
        self_call.value()
    );
    let error = self_call
        .value()
        .get("error")
        .and_then(HostValue::as_str)
        .unwrap_or_default();
    assert!(error.contains("SERVICE_REJECTED"), "{error}");
    assert!(error.contains("caller realm"), "{error}");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn two_instances_keep_loop_state_and_pending_approvals_isolated() {
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("", &[("call_a", "echo", "{\"text\":\"one\"}")]),
            tool_call_response("", &[("call_b", "echo", "{\"text\":\"two\"}")]),
            text_response("first done"),
            text_response("second done"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let directory = TestDirectory::new("isolation");
    let root = directory.path().join("packages");
    write_package(&root, "app", &app_manifest(), APP_SOURCE);
    write_package(
        &root,
        "helper",
        &plugin_manifest(false),
        &format!("{HELPER_BASE}\n{}", echo_tool_plugin_source()),
    );
    let first = start_bundle(&runtime, &root);
    let second = start_bundle(&runtime, &root);
    grant_tool_call(&runtime, &first, APP_ID);
    grant_tool_call(&runtime, &second, APP_ID);
    let first_loop = start_async_request(
        &runtime,
        &first,
        approval_request("first", HostValue::String("always".to_owned())),
    );
    let second_loop = start_async_request(
        &runtime,
        &second,
        approval_request("second", HostValue::String("always".to_owned())),
    );
    let first_token = wait_for_pending_token(&runtime, &first, "first");
    let second_token = wait_for_pending_token(&runtime, &second, "second");
    expect_ok(
        runtime.resolve_interaction(
            &first,
            InteractionResponse::new(first_token, ApprovalDecision::Approve, HostValue::Null),
        ),
        "resolve first",
    );
    let first_reply = take_loop_until_terminal(&runtime, &first, &first_loop, "first");
    assert_eq!(host_string(&first_reply, "state"), "completed");
    assert_eq!(
        first_reply
            .get("result")
            .and_then(|result| result.get("text"))
            .and_then(HostValue::as_str),
        Some("first done")
    );
    let second_snapshot = expect_ok(
        runtime.pending_interaction_snapshot(&second),
        "second still pending",
    );
    assert_eq!(second_snapshot.interactions().len(), 1);
    assert_eq!(second_snapshot.interactions()[0].token(), second_token);
    expect_ok(
        runtime.resolve_interaction(
            &second,
            InteractionResponse::new(second_token, ApprovalDecision::Deny, HostValue::Null),
        ),
        "resolve second",
    );
    let second_reply = take_loop_until_terminal(&runtime, &second, &second_loop, "second");
    assert_eq!(host_string(&second_reply, "state"), "completed");
    let result = second_reply
        .get("result")
        .unwrap_or_else(|| panic!("second result"));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("second done".to_owned()))
    );
    let contents = test_tool_message_contents(result);
    assert!(contents[0].contains("TOOL_DENIED"), "{}", contents[0]);
    expect_ok(block_on(runtime.stop_app(&first)), "stop first");
    expect_ok(block_on(runtime.stop_app(&second)), "stop second");
}

#[test]
fn cancelling_a_run_during_a_model_call_returns_run_cancelled() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = Arc::new(SequenceGenerator::new(
        [text_response("never")],
        Some(gate.clone()),
        Some(entered_tx),
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let (_directory, instance) = setup(&runtime, "cancel-model", "");
    let handle = expect_ok(
        runtime.start_run(&instance, "run_loop", loop_request("cancel me")),
        "start run",
    );
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the generator was not entered: {error}"),
    }
    assert!(runtime.cancel_run(handle.id()));
    gate.open();
    let error = expect_err(block_on(handle.wait()), "cancelled run");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn app_package_prompt_sections_work_async_and_fail_closed_in_blocked_sync_mode() {
    // Async start: the app realm is free when the loop task collects
    // sections, so the app package section is included deterministically.
    let generator = Arc::new(SequenceGenerator::new(
        [text_response("async app section")],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let directory = TestDirectory::new("app-section-async");
    let root = directory.path().join("packages");
    write_package(
        &root,
        "app",
        &app_manifest(),
        &format!(
            "{APP_SOURCE}\n{}",
            r#"
freya.prompt.register({ id = "app.section" }, function(context)
    return "APP:" .. context.input
end)
"#
        ),
    );
    write_package(&root, "helper", &plugin_manifest(false), HELPER_BASE);
    let instance = start_bundle(&runtime, &root);
    let loop_id = start_async_request(
        &runtime,
        &instance,
        HostValue::map([
            ("input".to_owned(), HostValue::String("hello".to_owned())),
            (
                "model".to_owned(),
                HostValue::String("scripted/model".to_owned()),
            ),
        ]),
    );
    let reply = take_loop_until_terminal(&runtime, &instance, &loop_id, "app section async");
    assert_eq!(host_string(&reply, "state"), "completed");
    let result = reply.get("result").unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("async app section".to_owned()))
    );
    let requests = generator.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.len(), 2);
    assert_eq!(requests[0].messages[0], Message::system("APP:hello"));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop async app");

    // Synchronous run from the app command blocks the app realm owner thread.
    // Collecting app sections from that blocked realm must fail closed with a
    // structured error instead of deadlocking both realms.
    let generator = Arc::new(SequenceGenerator::new(
        [text_response("unreachable")],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let directory = TestDirectory::new("app-section-sync");
    let root = directory.path().join("packages");
    write_package(
        &root,
        "app",
        &app_manifest(),
        &format!(
            "{APP_SOURCE}\n{}",
            r#"
freya.prompt.register({ id = "app.section" }, function(context)
    return "APP:" .. context.input
end)
"#
        ),
    );
    write_package(&root, "helper", &plugin_manifest(false), HELPER_BASE);
    let instance = start_bundle(&runtime, &root);
    let outcome = expect_ok(
        block_on(runtime.run(&instance, "run_loop", loop_request("blocked"))),
        "run sync with blocked app section",
    );
    let response = outcome.value();
    assert_eq!(response.get("ok"), Some(&HostValue::Bool(true)));
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(
        result.get("stop_reason"),
        Some(&HostValue::String("error".to_owned()))
    );
    let error = result.get("error").unwrap_or_else(|| panic!("loop error"));
    assert_eq!(host_string(error, "code"), "LOOP_PROMPT_FAILED");
    assert!(
        host_string(error, "message").contains("deadlock"),
        "the structured failure must explain the blocked realm: {error:?}"
    );
    assert_eq!(generator.request_count(), 0);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop sync app");
}

#[test]
fn prompt_and_hook_seams_reject_foreign_stopped_and_cancelled_callers() {
    let runtime = Runtime::without_provider();
    let source = r#"
freya.app.command("collect", function()
    local ok, reply = pcall(function()
        return freya.prompt.collect({ marker = "x" })
    end)
    if ok then return { ok = true } end
    return { ok = false, error = tostring(reply) }
end)
freya.app.command("hook", function()
    local ok, reply = pcall(function()
        return freya.hooks.invoke("test.hook", "observe", {})
    end)
    if ok then return { ok = true } end
    return { ok = false, error = tostring(reply) }
end)
"#;
    let app = LuaPackage::new("test.seam.guard", "1.0.0")
        .with_source(PackageSource::inline(source, "@test.seam.guard/init.lua"));
    let first = expect_ok(
        block_on(runtime.start_app(app.clone(), Vec::new())),
        "start first seam app",
    );
    let second = expect_ok(
        block_on(runtime.start_app(app, Vec::new())),
        "start second seam app",
    );
    let app_runtime = runtime
        .app_runtime(&first)
        .unwrap_or_else(|| panic!("active app runtime"));
    let spoofed = [
        (
            "foreign app",
            CallContext::new()
                .with_app("foreign.app")
                .with_instance(first.as_str())
                .with_plugin("test.seam.guard"),
        ),
        (
            "unknown instance",
            CallContext::new()
                .with_app("test.seam.guard")
                .with_instance("freya.instance.missing")
                .with_plugin("test.seam.guard"),
        ),
        (
            "foreign plugin",
            CallContext::new()
                .with_app("test.seam.guard")
                .with_instance(first.as_str())
                .with_plugin("foreign.plugin"),
        ),
    ];
    for (label, context) in spoofed {
        for command in ["collect", "hook"] {
            let value = expect_ok(
                block_on(app_runtime.invoke_command(command, HostValue::Null, &context)),
                label,
            );
            assert_eq!(
                value.get("ok"),
                Some(&HostValue::Bool(false)),
                "{label}/{command}: {value:?}"
            );
            let error = value
                .get("error")
                .and_then(HostValue::as_str)
                .unwrap_or_default();
            assert!(
                error.contains("EXTENSION_REJECTED"),
                "{label}/{command}: {error}"
            );
        }
    }
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled = CallContext::new()
        .with_app("test.seam.guard")
        .with_instance(first.as_str())
        .with_plugin("test.seam.guard")
        .with_cancellation(cancellation);
    let error = match block_on(app_runtime.invoke_command("collect", HostValue::Null, &cancelled)) {
        Ok(_) => panic!("a cancelled context must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.code(), freya_lua_host::LuaHostErrorCode::Cancelled);

    let report = expect_ok(block_on(runtime.stop_app(&first)), "stop first");
    assert!(report.scope_closed());
    let stale =
        match block_on(app_runtime.invoke_command("collect", HostValue::Null, &CallContext::new()))
        {
            Ok(_) => panic!("a stopped realm must be rejected"),
            Err(error) => error,
        };
    assert_eq!(stale.code(), freya_lua_host::LuaHostErrorCode::RealmClosed);
    let stopped = expect_err(
        block_on(runtime.collect_prompt_sections(
            &first,
            freya_runtime::PromptSectionRequest::new(HostValue::Null),
        )),
        "collect on stopped instance",
    );
    assert!(matches!(
        stopped.code(),
        RuntimeErrorCode::InstanceNotFound | RuntimeErrorCode::InstanceStopped
    ));
    let _ = second;
}

#[test]
fn failed_start_removes_its_record_and_does_not_poison_task_capacity() {
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("", &[("call_1", "echo", "{\"text\":\"pending\"}")]),
            text_response("recovered"),
        ],
        None,
        None,
    ));
    let limits = RealmLimits {
        max_tasks: 1,
        ..RealmLimits::default()
    };
    let runtime = runtime_with_lua_limits(Arc::clone(&generator), limits);
    let (_directory, instance) = setup(&runtime, "failed-start", echo_tool_plugin_source());
    grant_tool_call(&runtime, &instance, APP_ID);

    let first_id = start_async_request(
        &runtime,
        &instance,
        approval_request("hold task capacity", HostValue::String("always".to_owned())),
    );
    let _token = wait_for_pending_token(&runtime, &instance, "task capacity");

    let failed = loop_service_call(
        &runtime,
        &instance,
        HostValue::map([
            ("op".to_owned(), HostValue::String("start".to_owned())),
            ("request".to_owned(), loop_request("must fail to spawn")),
        ]),
    );
    assert_eq!(
        failed.get("ok"),
        Some(&HostValue::Bool(false)),
        "{failed:?}"
    );
    let error = failed
        .get("error")
        .unwrap_or_else(|| panic!("failure error"));
    assert_eq!(
        error.get("code"),
        Some(&HostValue::String("QUEUE_FULL".to_owned())),
        "{failed:?}"
    );
    assert_eq!(generator.request_count(), 1);

    // The failed start left no poisoned record: status and cancel report it
    // unknown, and the active task still owns the only task slot.
    for op in ["status", "cancel"] {
        let reply = loop_service_call(
            &runtime,
            &instance,
            HostValue::map([
                ("op".to_owned(), HostValue::String(op.to_owned())),
                (
                    "loop_id".to_owned(),
                    HostValue::String("freya.default_loop.2".to_owned()),
                ),
            ]),
        );
        assert_eq!(
            reply.get("found"),
            Some(&HostValue::Bool(false)),
            "{reply:?}"
        );
        assert_eq!(
            reply.get("state"),
            Some(&HostValue::String("unknown".to_owned())),
            "{reply:?}"
        );
    }

    // Cancelling the first task releases the slot; a new start succeeds and
    // the cancelled loop record settles cleanly.
    let cancelled = loop_service_call(
        &runtime,
        &instance,
        HostValue::map([
            ("op".to_owned(), HostValue::String("cancel".to_owned())),
            ("loop_id".to_owned(), HostValue::String(first_id.clone())),
        ]),
    );
    assert_eq!(
        cancelled.get("ok"),
        Some(&HostValue::Bool(true)),
        "{cancelled:?}"
    );
    assert_eq!(
        cancelled.get("cancelled"),
        Some(&HostValue::Bool(true)),
        "{cancelled:?}"
    );
    let terminal = take_loop_until_terminal(&runtime, &instance, &first_id, "cancelled loop");
    assert_eq!(host_string(&terminal, "state"), "cancelled");

    let recovery_id = start_async_request(&runtime, &instance, loop_request("recover"));
    let recovered = take_loop_until_terminal(&runtime, &instance, &recovery_id, "recovery loop");
    assert_eq!(host_string(&recovered, "state"), "completed");
    let result = recovered
        .get("result")
        .unwrap_or_else(|| panic!("recovery loop result"));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        result.get("text"),
        Some(&HostValue::String("recovered".to_owned()))
    );
    expect_ok(
        block_on(runtime.stop_app(&instance)),
        "stop failed-start app",
    );
}
