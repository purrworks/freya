//! Integration tests for the built-in `freya.subagent` Lua plugin package.
//!
//! These tests discover the real repository `bundles/subagent` plugin together
//! with the built-in `bundles/default-loop` provider, assemble a launchable
//! test app bundle, and drive the closed `freya.subagent` service with a real
//! `Runtime` and scripted providers. They assert bundle dependency resolution,
//! bounded default-loop execution over generic jobs, tool and prompt seams,
//! spec validation that preserves prior records, fan-out with concurrency
//! queuing, queued and gated-model cancellation, failure isolation, durable
//! `job:<id>` facts, two-instance isolation and stop cleanup.

mod common;

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    discover_packages, AppInstanceId, CapabilityDeclaration, CapabilityGrant, CapabilityRequest,
    EventLogKind, EventLogLimits, EventLogService, EventStreamId, HostValue, JobFailure, JobId,
    JobSpec, JobState, LuaPackage, PackageId, PackageKind, PackageSource, Runtime,
    RuntimeErrorCode,
};
use purr_kit::inference::Provider;
use purr_kit::inference::{
    FinishReason, GenerateResponse, Generator, ModelRef, ModelRequest, Outcome, Stream,
};
use purr_kit::message::{Content, Message, Part, Role, ToolArguments, ToolCall, ToolName};

use common::block_on;

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, label: &str) -> T {
    common::expect_ok(result.map_err(|error| format!("{label}: {error}")))
}

fn expect_err<T, E: fmt::Display>(result: Result<T, E>, label: &str) -> E {
    match result {
        Ok(_) => panic!("{label}: expected an error, got a successful result"),
        Err(error) => error,
    }
}

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

const APP_ID: &str = "freya.test.subagent-app";
const SUBAGENT_ID: &str = "freya.subagent";
const LOOP_ID: &str = "freya.default-loop";
const DEFAULT_MODEL: &str = "scripted/model";

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-subagent-{label}-{}-{counter}",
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
inject = ["freya.subagent"]

[execution]
instances = "single"
background = false

[metadata]
title = "Subagent test app"
description = "Fixture app for subagent orchestration integration tests"
"#
    )
}

const APP_SOURCE: &str = r#"
freya.app.command("ready", function()
    return { ready = true }
end)
"#;

const ECHO_TOOL_PLUGIN_SOURCE: &str = r#"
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

const PROMPT_SECTION_PLUGIN_SOURCE: &str = r#"
freya.prompt.register({ id = "test.subagent.section", priority = 0 }, function(context)
    return "SECTION:" .. tostring(context.marker) .. ":" .. tostring(context.input)
end)
"#;

struct SequenceGenerator {
    responses: Mutex<VecDeque<GenerateResponse>>,
    requests: Mutex<Vec<ModelRequest>>,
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
            gate,
            entered: Mutex::new(entered),
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        lock(&self.requests).clone()
    }

    async fn begin(&self, request: ModelRequest) -> purr_kit::Result<()> {
        lock(&self.requests).push(request);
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
        _model: &ModelRef,
        request: ModelRequest,
    ) -> purr_kit::Result<GenerateResponse> {
        self.begin(request).await?;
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

struct PromptGatedGenerator {
    gate: ScriptedGate,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl PromptGatedGenerator {
    fn new(gate: ScriptedGate, entered: std::sync::mpsc::Sender<()>) -> Self {
        Self {
            gate,
            entered: Mutex::new(Some(entered)),
        }
    }
}

#[async_trait::async_trait]
impl Generator for PromptGatedGenerator {
    async fn generate(
        &self,
        _model: &ModelRef,
        request: ModelRequest,
    ) -> purr_kit::Result<GenerateResponse> {
        let prompt = request
            .messages
            .last()
            .map(|message| message.content.as_text())
            .unwrap_or_default();
        let gated = prompt.contains("cancel durable");
        if gated {
            if let Some(entered) = lock(&self.entered).take() {
                let _ = entered.send(());
            }
            self.gate.wait().await;
        }
        Ok(text_response("durable answer"))
    }

    async fn generate_stream(
        &self,
        _model: &ModelRef,
        _request: ModelRequest,
    ) -> purr_kit::Result<Box<dyn Stream>> {
        Err(purr_kit::Error::unsupported(
            "the prompt-gated test generator is not streaming",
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
    expect_ok(ModelRef::new(DEFAULT_MODEL), "valid model ref")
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

fn scripted_runtime(text: &str) -> Runtime {
    let generator = expect_ok(
        ScriptedGenerator::with_text(DEFAULT_MODEL, text),
        "scripted generator",
    );
    Runtime::new(Provider::new(Arc::new(generator)))
}

fn runtime_with(generator: Arc<SequenceGenerator>) -> Runtime {
    Runtime::new(Provider::new(generator as Arc<dyn Generator>))
}

fn runtime_with_job_limits(
    generator: Arc<SequenceGenerator>,
    capacity: usize,
    concurrency: usize,
) -> Runtime {
    expect_ok(
        Runtime::with_job_limits(
            Provider::new(generator as Arc<dyn Generator>),
            capacity,
            concurrency,
        ),
        "Runtime::with_job_limits",
    )
}

fn scripted_runtime_with_job_limits(text: &str, capacity: usize, concurrency: usize) -> Runtime {
    let generator = expect_ok(
        ScriptedGenerator::with_text(DEFAULT_MODEL, text),
        "scripted generator",
    );
    expect_ok(
        Runtime::with_job_limits(Provider::new(Arc::new(generator)), capacity, concurrency),
        "Runtime::with_job_limits",
    )
}

fn package_id(value: &str) -> PackageId {
    expect_ok(PackageId::new(value), "valid package id")
}

fn start_subagent_app(runtime: &Runtime, extra_plugins: Vec<LuaPackage>) -> AppInstanceId {
    let directory = TestDirectory::new("bundle");
    let root = directory.path().join("packages");
    write_package(&root, "app", &app_manifest(), APP_SOURCE);
    let discovered = expect_ok(
        discover_packages(&[bundles_root(), root]),
        "discover built-in and fixture packages",
    );
    let bundle = expect_ok(
        discovered.assemble_bundle(&package_id(APP_ID)),
        "assemble subagent test bundle",
    );
    let plugin_ids: Vec<&str> = bundle
        .plugins()
        .iter()
        .map(|plugin| plugin.id().as_str())
        .collect();
    assert_eq!(
        plugin_ids,
        vec![LOOP_ID, SUBAGENT_ID],
        "the subagent test app bundle must carry the default-loop provider before freya.subagent"
    );
    let (app, mut plugins) = bundle.launch_packages();
    plugins.extend(extra_plugins);
    let instance = expect_ok(
        block_on(runtime.start_app(app, plugins)),
        "start subagent test app",
    );
    drop(directory);
    instance
}

fn service_call(runtime: &Runtime, instance: &AppInstanceId, arguments: HostValue) -> HostValue {
    expect_ok(
        block_on(runtime.call_service(instance, SUBAGENT_ID, arguments)),
        "call freya.subagent service",
    )
}

fn submit_arguments(spec: HostValue) -> HostValue {
    HostValue::map([
        ("op".to_owned(), HostValue::String("submit".to_owned())),
        ("spec".to_owned(), spec),
    ])
}

fn spec(input: &str, model: &str) -> HostValue {
    HostValue::map([
        ("input".to_owned(), HostValue::String(input.to_owned())),
        ("model".to_owned(), HostValue::String(model.to_owned())),
    ])
}

fn submit_spec(runtime: &Runtime, instance: &AppInstanceId, spec_value: HostValue) -> HostValue {
    service_call(runtime, instance, submit_arguments(spec_value))
}

fn submit_default(runtime: &Runtime, instance: &AppInstanceId, input: &str) -> HostValue {
    let reply = submit_spec(runtime, instance, spec(input, DEFAULT_MODEL));
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
    reply
}

fn id_arguments(op: &str, subagent_id: &str) -> HostValue {
    HostValue::map([
        ("op".to_owned(), HostValue::String(op.to_owned())),
        (
            "subagent_id".to_owned(),
            HostValue::String(subagent_id.to_owned()),
        ),
    ])
}

fn empty_op(op: &str) -> HostValue {
    HostValue::map([("op".to_owned(), HostValue::String(op.to_owned()))])
}

fn host_string(value: &HostValue, key: &str) -> String {
    match value.get(key) {
        Some(HostValue::String(text)) => text.clone(),
        other => panic!("expected string field `{key}`, got {other:?}"),
    }
}

fn host_array<'a>(value: &'a HostValue, key: &str) -> &'a [HostValue] {
    match value.get(key) {
        Some(HostValue::Array(items)) => items,
        other => panic!("expected array field `{key}`, got {other:?}"),
    }
}

fn failure_code(value: &HostValue) -> String {
    match value.get("error").and_then(|error| error.get("code")) {
        Some(HostValue::String(code)) => code.clone(),
        other => panic!("expected error.code string, got {other:?} in {value:?}"),
    }
}

fn assert_failure(value: &HostValue, expected_code: &str, label: &str) {
    assert_eq!(
        value.get("ok"),
        Some(&HostValue::Bool(false)),
        "{label}: expected a structured failure: {value:?}"
    );
    assert_eq!(failure_code(value), expected_code, "{label}: {value:?}");
}

fn job_id(value: &HostValue) -> JobId {
    let subagent_id = host_string(value, "subagent_id");
    assert_eq!(host_string(value, "job_id"), subagent_id);
    let digits = subagent_id
        .strip_prefix("job:")
        .unwrap_or_else(|| panic!("subagent id `{subagent_id}` is not a job id"));
    let sequence: u64 = digits
        .parse()
        .unwrap_or_else(|error| panic!("job id `{subagent_id}` is not numeric: {error}"));
    match JobId::new(sequence) {
        Some(id) => id,
        None => panic!("job id `{subagent_id}` must be non-zero"),
    }
}

fn wait_for_job_state(runtime: &Runtime, job_id: JobId, expected: JobState, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match runtime.job(&job_id) {
            Ok(record) if record.state() == expected => return,
            Ok(_) => {}
            Err(error) => panic!("{label}: job lookup failed: {error}"),
        }
        if Instant::now() >= deadline {
            panic!("{label}: job never reached {expected}");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_job_record(runtime: &Runtime, job_id: JobId, label: &str) -> freya_runtime::JobRecord {
    match block_on(runtime.wait_job(&job_id)) {
        Ok(record) => record,
        Err(error) => panic!("{label}: wait failed: {error}"),
    }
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

fn echo_tool_plugin() -> LuaPackage {
    LuaPackage::new("test.subagent.echo-tools", "1.0.0").with_source(PackageSource::inline(
        ECHO_TOOL_PLUGIN_SOURCE,
        "@test.subagent.echo-tools/init.lua",
    ))
}

fn prompt_section_plugin() -> LuaPackage {
    LuaPackage::new("test.subagent.prompt-section", "1.0.0").with_source(PackageSource::inline(
        PROMPT_SECTION_PLUGIN_SOURCE,
        "@test.subagent.prompt-section/init.lua",
    ))
}

fn blocker_job(runtime: &Runtime, instance: &AppInstanceId) -> (JobId, freya_runtime::JobHandle) {
    let spec = expect_ok(
        JobSpec::new("subagent-blocker", HostValue::Null),
        "blocker job spec",
    );
    let handle = expect_ok(
        runtime.submit_job(instance, SUBAGENT_ID, spec, |_context, _input| {
            Box::pin(std::future::pending::<Result<HostValue, JobFailure>>())
        }),
        "submit blocker job",
    );
    let job_id = handle.job_id();
    wait_for_job_state(runtime, job_id, JobState::Running, "blocker job");
    (job_id, handle)
}

#[test]
fn subagent_bundle_discovers_plugin_and_runs_a_bounded_default_loop_job() {
    let discovered = expect_ok(
        discover_packages(&[bundles_root()]),
        "discover built-in bundles",
    );
    let package = discovered
        .get(&package_id(SUBAGENT_ID))
        .unwrap_or_else(|| panic!("the built-in {SUBAGENT_ID} plugin must be discovered"));
    assert_eq!(package.kind(), PackageKind::Plugin);
    assert_eq!(
        package.manifest().metadata().title(),
        Some("Freya subagent")
    );
    assert!(package
        .manifest()
        .provides()
        .iter()
        .any(|service| service.as_str() == "freya.subagent"));
    assert!(package
        .manifest()
        .requires()
        .iter()
        .any(|service| service.as_str() == "freya.default_loop"));
    let app_bundles = expect_ok(discovered.app_bundles(), "assemble built-in bundles");
    let app_ids: Vec<&str> = app_bundles
        .iter()
        .map(|bundle| bundle.app_id().as_str())
        .collect();
    assert_eq!(
        app_ids,
        vec!["freya.automation", "freya.chat"],
        "the subagent plugin alone must not register a launchable app bundle"
    );

    let generator = Arc::new(SequenceGenerator::new(
        [text_response("subagent answer")],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let instance = start_subagent_app(&runtime, Vec::new());
    let submit = submit_default(&runtime, &instance, "do bounded work");
    let subagent_id = host_string(&submit, "subagent_id");
    let job_id = job_id(&submit);
    assert_eq!(
        submit.get("state"),
        Some(&HostValue::String("queued".to_owned()))
    );
    assert!(host_string(&submit, "label").starts_with("subagent: do bounded work"));

    let record = wait_job_record(&runtime, job_id, "subagent job");
    assert_eq!(record.state(), JobState::Succeeded);
    assert_eq!(record.plugin_id().as_str(), SUBAGENT_ID);
    let value = record
        .result()
        .unwrap_or_else(|| panic!("succeeded subagent job must carry its bounded result"));
    assert_eq!(value.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        value.get("stop_reason"),
        Some(&HostValue::String("completed".to_owned()))
    );
    assert_eq!(
        value.get("text"),
        Some(&HostValue::String("subagent answer".to_owned()))
    );
    assert_eq!(
        value.get("model"),
        Some(&HostValue::String(DEFAULT_MODEL.to_owned()))
    );
    assert_eq!(value.get("turns"), Some(&HostValue::Integer(1)));
    assert_eq!(value.get("tool_calls"), Some(&HostValue::Integer(0)));
    let messages = host_array(value, "messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[0].get("role"),
        Some(&HostValue::String("user".to_owned()))
    );
    assert_eq!(
        messages[0].get("text"),
        Some(&HostValue::String("do bounded work".to_owned()))
    );
    assert_eq!(
        messages[1].get("role"),
        Some(&HostValue::String("assistant".to_owned()))
    );
    assert_eq!(
        messages[1].get("text"),
        Some(&HostValue::String("subagent answer".to_owned()))
    );

    let status = service_call(&runtime, &instance, id_arguments("status", &subagent_id));
    assert_eq!(status.get("ok"), Some(&HostValue::Bool(true)), "{status:?}");
    assert_eq!(status.get("found"), Some(&HostValue::Bool(true)));
    assert_eq!(
        status.get("state"),
        Some(&HostValue::String("succeeded".to_owned()))
    );
    assert_eq!(
        status.get("result").and_then(|result| result.get("text")),
        Some(&HostValue::String("subagent answer".to_owned()))
    );
    let result = service_call(&runtime, &instance, id_arguments("result", &subagent_id));
    assert_eq!(result.get("ok"), Some(&HostValue::Bool(true)), "{result:?}");
    assert_eq!(
        result.get("state"),
        Some(&HostValue::String("succeeded".to_owned()))
    );

    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(listed.get("ok"), Some(&HostValue::Bool(true)), "{listed:?}");
    assert_eq!(listed.get("count"), Some(&HostValue::Integer(1)));
    assert_eq!(listed.get("active"), Some(&HostValue::Integer(0)));
    assert_eq!(listed.get("finished"), Some(&HostValue::Integer(1)));
    let entries = host_array(&listed, "entries");
    assert_eq!(
        entries[0].get("subagent_id"),
        Some(&HostValue::String(subagent_id.clone()))
    );
    assert_eq!(
        entries[0].get("state"),
        Some(&HostValue::String("succeeded".to_owned()))
    );

    let requests = generator.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[0].messages[0].role, Role::User);
    assert_eq!(
        requests[0].messages[0].content.as_text(),
        "user: do bounded work"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop subagent app");
}

#[test]
fn subagent_runs_tool_calls_with_a_loop_grant_and_assembles_prompt_context() {
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response(
                "calling echo",
                &[("call_1", "echo", "{\"text\":\"hello\"}")],
            ),
            text_response("final after tool"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let instance = start_subagent_app(&runtime, vec![echo_tool_plugin(), prompt_section_plugin()]);
    grant_tool_call(&runtime, &instance, APP_ID);
    let spec_value = HostValue::map([
        (
            "input".to_owned(),
            HostValue::String("use the tool".to_owned()),
        ),
        (
            "model".to_owned(),
            HostValue::String(DEFAULT_MODEL.to_owned()),
        ),
        (
            "system".to_owned(),
            HostValue::String("base system".to_owned()),
        ),
        (
            "prompt_context".to_owned(),
            HostValue::map([
                (
                    "input".to_owned(),
                    HostValue::String("ctx input".to_owned()),
                ),
                ("marker".to_owned(), HostValue::String("m1".to_owned())),
            ]),
        ),
    ]);
    let submit = submit_spec(&runtime, &instance, spec_value);
    assert_eq!(submit.get("ok"), Some(&HostValue::Bool(true)), "{submit:?}");
    let subagent_id = host_string(&submit, "subagent_id");
    let job_id = job_id(&submit);
    let record = wait_job_record(&runtime, job_id, "tool subagent job");
    assert_eq!(record.state(), JobState::Succeeded);
    let value = record.result().unwrap_or_else(|| panic!("job result"));
    assert_eq!(
        value.get("text"),
        Some(&HostValue::String("final after tool".to_owned()))
    );
    assert_eq!(value.get("tool_calls"), Some(&HostValue::Integer(1)));
    assert_eq!(value.get("turns"), Some(&HostValue::Integer(2)));
    let messages = host_array(value, "messages");
    let tool_messages: Vec<String> = messages
        .iter()
        .filter(|message| message.get("role") == Some(&HostValue::String("tool".to_owned())))
        .filter_map(|message| message.get("content").and_then(HostValue::as_str))
        .map(str::to_owned)
        .collect();
    assert_eq!(tool_messages.len(), 1);
    assert!(
        tool_messages[0].contains("\"echoed\":\"hello\""),
        "bounded tool result must carry the echo value: {tool_messages:?}"
    );
    let requests = generator.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let system = request
            .messages
            .first()
            .filter(|message| message.role == Role::System)
            .map(|message| message.content.as_text())
            .unwrap_or_default();
        assert!(
            system.contains("base system") && system.contains("SECTION:m1:ctx input"),
            "assembled system prompt must keep the base text and the prompt section: {system}"
        );
    }
    let second_prompt = requests[1]
        .messages
        .last()
        .map(|message| message.content.as_text())
        .unwrap_or_default();
    assert!(
        second_prompt.contains("tool_result call_1 echo:"),
        "the second model request must carry the tool result: {second_prompt}"
    );
    let status = service_call(&runtime, &instance, id_arguments("status", &subagent_id));
    assert_eq!(
        status.get("state"),
        Some(&HostValue::String("succeeded".to_owned())),
        "{status:?}"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop subagent app");
}

#[test]
fn subagent_rejects_malformed_oversized_and_non_never_requests_preserving_records() {
    let runtime = scripted_runtime("kept");
    let instance = start_subagent_app(&runtime, Vec::new());
    let first = submit_default(&runtime, &instance, "valid task");
    let first_id = host_string(&first, "subagent_id");
    let first_job = job_id(&first);
    let record = wait_job_record(&runtime, first_job, "initial subagent job");
    assert_eq!(record.state(), JobState::Succeeded);

    let non_table = expect_ok(
        block_on(runtime.call_service(
            &instance,
            SUBAGENT_ID,
            HostValue::String("not an operation".to_owned()),
        )),
        "call with non-table operation",
    );
    assert_failure(
        &non_table,
        "SUBAGENT_INVALID_REQUEST",
        "non-table operation",
    );

    let cases: Vec<(&str, HostValue, &str)> = vec![
        (
            "unknown op",
            HostValue::map([("op".to_owned(), HostValue::String("bogus".to_owned()))]),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "unknown list field",
            HostValue::map([
                ("op".to_owned(), HostValue::String("list".to_owned())),
                ("extra".to_owned(), HostValue::Bool(true)),
            ]),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "missing op",
            HostValue::map([(
                "subagent_id".to_owned(),
                HostValue::String("job:1".to_owned()),
            )]),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "missing spec",
            HostValue::map([("op".to_owned(), HostValue::String("submit".to_owned()))]),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "unknown submit field",
            HostValue::map([
                ("op".to_owned(), HostValue::String("submit".to_owned())),
                ("spec".to_owned(), spec("ok", DEFAULT_MODEL)),
                ("extra".to_owned(), HostValue::Bool(true)),
            ]),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "spec not a table",
            HostValue::map([
                ("op".to_owned(), HostValue::String("submit".to_owned())),
                ("spec".to_owned(), HostValue::String("bad".to_owned())),
            ]),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "unknown spec field",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                ("extra".to_owned(), HostValue::Bool(true)),
            ])),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "missing input",
            submit_arguments(HostValue::map([(
                "model".to_owned(),
                HostValue::String(DEFAULT_MODEL.to_owned()),
            )])),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "non-string input",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::Integer(7)),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
            ])),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "empty input",
            submit_arguments(spec("   \n\t", DEFAULT_MODEL)),
            "SUBAGENT_EMPTY_INPUT",
        ),
        (
            "oversized input",
            submit_arguments(spec(&"x".repeat(16385), DEFAULT_MODEL)),
            "SUBAGENT_INPUT_TOO_LARGE",
        ),
        (
            "missing model",
            submit_arguments(HostValue::map([(
                "input".to_owned(),
                HostValue::String("ok".to_owned()),
            )])),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "empty model",
            submit_arguments(spec("ok", "")),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "oversized model",
            submit_arguments(spec("ok", &"m".repeat(257))),
            "SUBAGENT_MODEL_TOO_LARGE",
        ),
        (
            "non-string system",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                ("system".to_owned(), HostValue::Bool(false)),
            ])),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "oversized system",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                ("system".to_owned(), HostValue::String("s".repeat(16385))),
            ])),
            "SUBAGENT_SYSTEM_TOO_LARGE",
        ),
        (
            "oversized prompt_context",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                (
                    "prompt_context".to_owned(),
                    HostValue::String("c".repeat(65536)),
                ),
            ])),
            "SUBAGENT_PROMPT_CONTEXT_TOO_LARGE",
        ),
        (
            "invalid policy type",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                ("policy".to_owned(), HostValue::String("fast".to_owned())),
            ])),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "policy unknown field",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                (
                    "policy".to_owned(),
                    HostValue::map([("turns".to_owned(), HostValue::Integer(2))]),
                ),
            ])),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "policy non-integer",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                (
                    "policy".to_owned(),
                    HostValue::map([("max_turns".to_owned(), HostValue::String("2".to_owned()))]),
                ),
            ])),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "policy out of range",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                (
                    "policy".to_owned(),
                    HostValue::map([("max_turns".to_owned(), HostValue::Integer(0))]),
                ),
            ])),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "approval always",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                (
                    "approval".to_owned(),
                    HostValue::String("always".to_owned()),
                ),
            ])),
            "SUBAGENT_APPROVAL_UNSUPPORTED",
        ),
        (
            "approval table",
            submit_arguments(HostValue::map([
                ("input".to_owned(), HostValue::String("ok".to_owned())),
                (
                    "model".to_owned(),
                    HostValue::String(DEFAULT_MODEL.to_owned()),
                ),
                (
                    "approval".to_owned(),
                    HostValue::map([(
                        "tool_names".to_owned(),
                        HostValue::Array(vec![HostValue::String("echo".to_owned())]),
                    )]),
                ),
            ])),
            "SUBAGENT_APPROVAL_UNSUPPORTED",
        ),
        (
            "malformed id",
            id_arguments("status", "not-a-job"),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "zero job id",
            id_arguments("status", "job:0"),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "forged status id",
            id_arguments("status", "job:999999999"),
            "SUBAGENT_UNKNOWN",
        ),
        (
            "forged result id",
            id_arguments("result", "job:999999999"),
            "SUBAGENT_UNKNOWN",
        ),
        (
            "forged cancel id",
            id_arguments("cancel", "job:999999999"),
            "SUBAGENT_UNKNOWN",
        ),
        (
            "unknown status field",
            HostValue::map([
                ("op".to_owned(), HostValue::String("status".to_owned())),
                (
                    "subagent_id".to_owned(),
                    HostValue::String(first_id.clone()),
                ),
                ("extra".to_owned(), HostValue::Bool(true)),
            ]),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "fan_out empty",
            HostValue::map([
                ("op".to_owned(), HostValue::String("fan_out".to_owned())),
                ("specs".to_owned(), HostValue::Array(Vec::new())),
            ]),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "fan_out too large",
            HostValue::map([
                ("op".to_owned(), HostValue::String("fan_out".to_owned())),
                (
                    "specs".to_owned(),
                    HostValue::Array(
                        (0..9)
                            .map(|_| spec("ok", DEFAULT_MODEL))
                            .collect::<Vec<_>>(),
                    ),
                ),
            ]),
            "SUBAGENT_INVALID_REQUEST",
        ),
        (
            "fan_out invalid spec",
            HostValue::map([
                ("op".to_owned(), HostValue::String("fan_out".to_owned())),
                (
                    "specs".to_owned(),
                    HostValue::Array(vec![spec("ok", DEFAULT_MODEL), spec("   ", DEFAULT_MODEL)]),
                ),
            ]),
            "SUBAGENT_EMPTY_INPUT",
        ),
    ];
    for (label, arguments, expected) in cases {
        let reply = service_call(&runtime, &instance, arguments);
        assert_failure(&reply, expected, label);
    }

    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(
        listed.get("count"),
        Some(&HostValue::Integer(1)),
        "{listed:?}"
    );
    let status = service_call(&runtime, &instance, id_arguments("status", &first_id));
    assert_eq!(
        status.get("state"),
        Some(&HostValue::String("succeeded".to_owned())),
        "{status:?}"
    );
    assert_eq!(
        status.get("result").and_then(|result| result.get("text")),
        Some(&HostValue::String("kept".to_owned()))
    );
    assert_eq!(
        expect_ok(runtime.list_jobs(&instance), "list host jobs").len(),
        1,
        "rejected requests must never submit host jobs"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop subagent app");
}

#[test]
fn subagent_fan_out_queues_by_concurrency_and_preserves_submission_order() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = Arc::new(SequenceGenerator::new(
        [
            text_response("first"),
            text_response("second"),
            text_response("third"),
        ],
        Some(gate.clone()),
        Some(entered_tx),
    ));
    let runtime = runtime_with_job_limits(Arc::clone(&generator), 8, 1);
    let instance = start_subagent_app(&runtime, Vec::new());
    let fan_out = HostValue::map([
        ("op".to_owned(), HostValue::String("fan_out".to_owned())),
        (
            "specs".to_owned(),
            HostValue::Array(vec![
                spec("one", DEFAULT_MODEL),
                spec("two", DEFAULT_MODEL),
                spec("three", DEFAULT_MODEL),
            ]),
        ),
    ]);
    let reply = service_call(&runtime, &instance, fan_out);
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
    assert_eq!(reply.get("count"), Some(&HostValue::Integer(3)));
    let submitted = host_array(&reply, "subagents").to_vec();
    assert_eq!(submitted.len(), 3);
    let job_ids: Vec<JobId> = submitted.iter().map(job_id).collect();
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the scripted provider was not entered: {error}"),
    }
    let jobs = expect_ok(runtime.list_jobs(&instance), "list host jobs");
    let subagent_jobs: Vec<&freya_runtime::JobSummary> = jobs
        .iter()
        .filter(|job| job.plugin_id().as_str() == SUBAGENT_ID)
        .collect();
    assert_eq!(subagent_jobs.len(), 3);
    assert_eq!(subagent_jobs[0].state(), JobState::Running);
    assert_eq!(subagent_jobs[1].state(), JobState::Queued);
    assert_eq!(subagent_jobs[2].state(), JobState::Queued);
    assert_eq!(subagent_jobs[0].job_id(), job_ids[0]);
    assert_eq!(subagent_jobs[1].job_id(), job_ids[1]);
    assert_eq!(subagent_jobs[2].job_id(), job_ids[2]);

    gate.open();
    let expected_texts = ["first", "second", "third"];
    let expected_inputs = ["one", "two", "three"];
    for (index, expected_text) in expected_texts.iter().enumerate() {
        let record = wait_job_record(&runtime, job_ids[index], "fan-out job");
        assert_eq!(record.state(), JobState::Succeeded);
        let value = record.result().unwrap_or_else(|| panic!("fan-out result"));
        assert_eq!(
            value.get("text"),
            Some(&HostValue::String((*expected_text).to_owned())),
            "serialized concurrency must preserve submission order"
        );
        let messages = host_array(value, "messages");
        assert_eq!(
            messages[0].get("text"),
            Some(&HostValue::String(expected_inputs[index].to_owned()))
        );
    }
    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(
        listed.get("count"),
        Some(&HostValue::Integer(3)),
        "{listed:?}"
    );
    assert_eq!(listed.get("active"), Some(&HostValue::Integer(0)));
    assert_eq!(listed.get("finished"), Some(&HostValue::Integer(3)));
    let entries = host_array(&listed, "entries");
    for (index, entry) in entries.iter().enumerate() {
        assert_eq!(
            entry.get("subagent_id"),
            Some(&HostValue::String(job_ids[index].to_string()))
        );
        assert_eq!(
            entry.get("state"),
            Some(&HostValue::String("succeeded".to_owned()))
        );
    }
    let first_status = service_call(
        &runtime,
        &instance,
        id_arguments("status", &job_ids[0].to_string()),
    );
    assert_eq!(
        first_status
            .get("result")
            .and_then(|result| result.get("text")),
        Some(&HostValue::String("first".to_owned()))
    );
    let second_result = service_call(
        &runtime,
        &instance,
        id_arguments("result", &job_ids[1].to_string()),
    );
    assert_eq!(
        second_result
            .get("result")
            .and_then(|result| result.get("text")),
        Some(&HostValue::String("second".to_owned()))
    );
    assert_eq!(generator.requests().len(), 3);
    expect_ok(block_on(runtime.stop_app(&instance)), "stop subagent app");
}

#[test]
fn subagent_queued_status_result_cancel_clear_and_idempotence_are_bounded() {
    let runtime = scripted_runtime_with_job_limits("unused", 4, 1);
    let instance = start_subagent_app(&runtime, Vec::new());
    let (blocker_id, blocker_handle) = blocker_job(&runtime, &instance);

    let submitted = submit_default(&runtime, &instance, "queued task");
    let subagent_id = host_string(&submitted, "subagent_id");
    let queued_job = job_id(&submitted);
    wait_for_job_state(&runtime, queued_job, JobState::Queued, "queued subagent");

    let status = service_call(&runtime, &instance, id_arguments("status", &subagent_id));
    assert_eq!(status.get("ok"), Some(&HostValue::Bool(true)), "{status:?}");
    assert_eq!(status.get("found"), Some(&HostValue::Bool(true)));
    assert_eq!(
        status.get("state"),
        Some(&HostValue::String("queued".to_owned()))
    );
    assert!(status.get("result").is_none());
    assert!(status.get("error").is_none());

    let result = service_call(&runtime, &instance, id_arguments("result", &subagent_id));
    assert_failure(&result, "SUBAGENT_NOT_FINISHED", "active result");
    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(
        listed.get("count"),
        Some(&HostValue::Integer(1)),
        "{listed:?}"
    );
    assert_eq!(listed.get("active"), Some(&HostValue::Integer(1)));
    assert_eq!(listed.get("finished"), Some(&HostValue::Integer(0)));
    assert_eq!(
        host_array(&listed, "entries")[0].get("state"),
        Some(&HostValue::String("queued".to_owned()))
    );

    let cancelled = service_call(&runtime, &instance, id_arguments("cancel", &subagent_id));
    assert_eq!(
        cancelled.get("ok"),
        Some(&HostValue::Bool(true)),
        "{cancelled:?}"
    );
    assert_eq!(cancelled.get("cancelled"), Some(&HostValue::Bool(true)));
    assert_eq!(
        cancelled.get("state"),
        Some(&HostValue::String("cancelled".to_owned()))
    );
    assert_eq!(
        runtime.job(&queued_job).map(|record| record.state()),
        Ok(JobState::Cancelled)
    );
    let repeated = service_call(&runtime, &instance, id_arguments("cancel", &subagent_id));
    assert_eq!(
        repeated.get("ok"),
        Some(&HostValue::Bool(true)),
        "{repeated:?}"
    );
    assert_eq!(repeated.get("cancelled"), Some(&HostValue::Bool(false)));
    assert_eq!(
        repeated.get("state"),
        Some(&HostValue::String("cancelled".to_owned()))
    );
    let terminal_result = service_call(&runtime, &instance, id_arguments("result", &subagent_id));
    assert_eq!(
        terminal_result.get("ok"),
        Some(&HostValue::Bool(false)),
        "{terminal_result:?}"
    );
    assert_eq!(failure_code(&terminal_result), "SUBAGENT_CANCELLED");
    assert_eq!(
        terminal_result.get("state"),
        Some(&HostValue::String("cancelled".to_owned()))
    );

    let second = submit_default(&runtime, &instance, "clear me");
    let second_id = host_string(&second, "subagent_id");
    let second_job = job_id(&second);
    wait_for_job_state(
        &runtime,
        second_job,
        JobState::Queued,
        "second queued subagent",
    );
    let cleared = service_call(&runtime, &instance, empty_op("clear"));
    assert_eq!(
        cleared.get("ok"),
        Some(&HostValue::Bool(true)),
        "{cleared:?}"
    );
    assert_eq!(cleared.get("cleared"), Some(&HostValue::Integer(2)));
    assert_eq!(cleared.get("cancelled"), Some(&HostValue::Integer(1)));
    assert_eq!(
        runtime.job(&second_job).map(|record| record.state()),
        Ok(JobState::Cancelled)
    );
    let cleared_list = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(cleared_list.get("count"), Some(&HostValue::Integer(0)));
    let stale_status = service_call(&runtime, &instance, id_arguments("status", &second_id));
    assert_failure(&stale_status, "SUBAGENT_UNKNOWN", "cleared subagent status");

    assert_eq!(runtime.cancel_job(&blocker_id), Ok(true));
    match block_on(blocker_handle.wait()) {
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::JobCancelled),
        Ok(record) => panic!("blocker job must be cancelled, got {}", record.state()),
    }
    expect_ok(block_on(runtime.stop_app(&instance)), "stop subagent app");
}

#[test]
fn subagent_cancellation_during_a_gated_model_settles_cancelled_without_blocking() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = Arc::new(SequenceGenerator::new(
        [text_response("never")],
        Some(gate.clone()),
        Some(entered_tx),
    ));
    let runtime = runtime_with_job_limits(Arc::clone(&generator), 4, 2);
    let instance = start_subagent_app(&runtime, Vec::new());
    let submitted = submit_default(&runtime, &instance, "cancel me");
    let subagent_id = host_string(&submitted, "subagent_id");
    let job_id = job_id(&submitted);
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the scripted provider was not entered: {error}"),
    }
    assert_eq!(runtime.cancel_job(&job_id), Ok(true));
    match block_on(runtime.wait_job(&job_id)) {
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::JobCancelled),
        Ok(record) => panic!(
            "cancelled subagent job must settle cancelled, got {}",
            record.state()
        ),
    }
    // The job cancellation token unwinds the default-loop model wait, so the
    // subagent realm serves the reconciliation status promptly while the model
    // gate is still closed.
    let status = service_call(&runtime, &instance, id_arguments("status", &subagent_id));
    assert_eq!(status.get("ok"), Some(&HostValue::Bool(true)), "{status:?}");
    assert_eq!(
        status.get("state"),
        Some(&HostValue::String("cancelled".to_owned())),
        "{status:?}"
    );
    let idempotent = service_call(&runtime, &instance, id_arguments("cancel", &subagent_id));
    assert_eq!(
        idempotent.get("ok"),
        Some(&HostValue::Bool(true)),
        "{idempotent:?}"
    );
    assert_eq!(idempotent.get("cancelled"), Some(&HostValue::Bool(false)));
    assert_eq!(
        idempotent.get("state"),
        Some(&HostValue::String("cancelled".to_owned()))
    );
    let result = service_call(&runtime, &instance, id_arguments("result", &subagent_id));
    assert_eq!(failure_code(&result), "SUBAGENT_CANCELLED", "{result:?}");
    gate.open();
    expect_ok(block_on(runtime.stop_app(&instance)), "stop subagent app");
}

#[test]
fn subagent_failures_isolate_to_one_job_and_preserve_prior_results() {
    let runtime = scripted_runtime("still works");
    let instance = start_subagent_app(&runtime, Vec::new());
    let good = submit_default(&runtime, &instance, "good job");
    let good_id = host_string(&good, "subagent_id");
    let good_record = wait_job_record(&runtime, job_id(&good), "good subagent");
    assert_eq!(good_record.state(), JobState::Succeeded);

    let bad_submit = submit_spec(&runtime, &instance, spec("bad model", "not-a-model"));
    assert_eq!(
        bad_submit.get("ok"),
        Some(&HostValue::Bool(true)),
        "{bad_submit:?}"
    );
    let bad_id = host_string(&bad_submit, "subagent_id");
    let bad_record = wait_job_record(&runtime, job_id(&bad_submit), "bad subagent");
    assert_eq!(bad_record.state(), JobState::Failed);
    let failure = bad_record
        .failure()
        .unwrap_or_else(|| panic!("failed job must carry a failure"));
    assert_eq!(failure.code(), "CALLBACK_FAILED");
    assert!(
        failure.message().contains("SUBAGENT_LOOP_FAILED")
            && failure.message().contains("LOOP_MODEL_FAILED"),
        "job failure must preserve the loop failure marker: {failure:?}"
    );
    let status = service_call(&runtime, &instance, id_arguments("status", &bad_id));
    assert_eq!(status.get("ok"), Some(&HostValue::Bool(true)), "{status:?}");
    assert_eq!(
        status.get("state"),
        Some(&HostValue::String("failed".to_owned()))
    );
    let error = status
        .get("error")
        .unwrap_or_else(|| panic!("failed status error"));
    assert_eq!(
        error.get("code"),
        Some(&HostValue::String("SUBAGENT_LOOP_FAILED".to_owned())),
        "{error:?}"
    );
    assert!(
        error
            .get("message")
            .and_then(HostValue::as_str)
            .is_some_and(|message| message.contains("LOOP_MODEL_FAILED")),
        "{error:?}"
    );
    let job_error = status
        .get("job_error")
        .unwrap_or_else(|| panic!("raw job error"));
    assert_eq!(
        job_error.get("code"),
        Some(&HostValue::String("CALLBACK_FAILED".to_owned()))
    );
    let result = service_call(&runtime, &instance, id_arguments("result", &bad_id));
    assert_eq!(
        result.get("ok"),
        Some(&HostValue::Bool(false)),
        "{result:?}"
    );
    assert_eq!(failure_code(&result), "SUBAGENT_LOOP_FAILED");

    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(
        listed.get("count"),
        Some(&HostValue::Integer(2)),
        "{listed:?}"
    );
    assert_eq!(listed.get("active"), Some(&HostValue::Integer(0)));
    assert_eq!(listed.get("finished"), Some(&HostValue::Integer(2)));
    let entries = host_array(&listed, "entries");
    assert_eq!(
        entries[0].get("subagent_id"),
        Some(&HostValue::String(good_id.clone()))
    );
    assert_eq!(
        entries[0].get("state"),
        Some(&HostValue::String("succeeded".to_owned()))
    );
    assert_eq!(
        entries[1].get("state"),
        Some(&HostValue::String("failed".to_owned()))
    );
    assert_eq!(
        entries[1].get("error").and_then(|error| error.get("code")),
        Some(&HostValue::String("SUBAGENT_LOOP_FAILED".to_owned()))
    );

    let good_status = service_call(&runtime, &instance, id_arguments("status", &good_id));
    assert_eq!(
        good_status
            .get("result")
            .and_then(|result| result.get("text")),
        Some(&HostValue::String("still works".to_owned())),
        "a failed subagent must not disturb earlier results"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop subagent app");
}

#[test]
fn subagent_tool_errors_are_model_facing_and_policy_limits_fail_bounded() {
    // A model tool call without a host grant becomes a model-facing error and
    // the loop still completes successfully.
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("denied tool", &[("call_1", "echo", "{\"text\":\"hello\"}")]),
            text_response("recovered after tool error"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let instance = start_subagent_app(&runtime, vec![echo_tool_plugin()]);
    let submit = submit_default(&runtime, &instance, "use denied tool");
    let record = wait_job_record(&runtime, job_id(&submit), "denied tool subagent");
    assert_eq!(record.state(), JobState::Succeeded);
    let value = record.result().unwrap_or_else(|| panic!("tool result"));
    assert_eq!(
        value.get("text"),
        Some(&HostValue::String("recovered after tool error".to_owned()))
    );
    assert_eq!(value.get("tool_calls"), Some(&HostValue::Integer(1)));
    let messages = host_array(value, "messages");
    let tool_messages: Vec<String> = messages
        .iter()
        .filter(|message| message.get("role") == Some(&HostValue::String("tool".to_owned())))
        .filter_map(|message| message.get("content").and_then(HostValue::as_str))
        .map(str::to_owned)
        .collect();
    assert_eq!(tool_messages.len(), 1);
    assert!(
        tool_messages[0].contains("TOOL_DENIED"),
        "ungranted tool call must stay model-facing: {tool_messages:?}"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop subagent app");

    // A policy limit stops the loop and maps to a bounded SUBAGENT_LOOP_FAILED.
    let generator = Arc::new(SequenceGenerator::new(
        [tool_call_response("limit", &[("call_1", "missing", "{}")])],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let instance = start_subagent_app(&runtime, Vec::new());
    let policy_spec = HostValue::map([
        ("input".to_owned(), HostValue::String("limited".to_owned())),
        (
            "model".to_owned(),
            HostValue::String(DEFAULT_MODEL.to_owned()),
        ),
        (
            "policy".to_owned(),
            HostValue::map([("max_turns".to_owned(), HostValue::Integer(1))]),
        ),
    ]);
    let submit = submit_spec(&runtime, &instance, policy_spec);
    assert_eq!(submit.get("ok"), Some(&HostValue::Bool(true)), "{submit:?}");
    let record = wait_job_record(&runtime, job_id(&submit), "limited subagent");
    assert_eq!(record.state(), JobState::Failed);
    let failure = record.failure().unwrap_or_else(|| panic!("limit failure"));
    assert!(
        failure.message().contains("SUBAGENT_LOOP_FAILED")
            && failure.message().contains("LOOP_MAX_TURNS"),
        "policy limit failure must preserve the loop code: {failure:?}"
    );
    let status = service_call(
        &runtime,
        &instance,
        id_arguments("status", &host_string(&submit, "subagent_id")),
    );
    assert!(
        status
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(HostValue::as_str)
            .is_some_and(|message| message.contains("LOOP_MAX_TURNS")),
        "{status:?}"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop limited app");
}

#[test]
fn subagent_records_evict_the_oldest_terminal_entry_deterministically() {
    let runtime = scripted_runtime("evicted run");
    let instance = start_subagent_app(&runtime, Vec::new());
    let mut ids = Vec::new();
    for index in 0..16 {
        let submit = submit_default(&runtime, &instance, &format!("task {index}"));
        let id = host_string(&submit, "subagent_id");
        let record = wait_job_record(&runtime, job_id(&submit), "retention subagent");
        assert_eq!(record.state(), JobState::Succeeded);
        ids.push(id);
    }
    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(
        listed.get("count"),
        Some(&HostValue::Integer(16)),
        "{listed:?}"
    );
    assert_eq!(listed.get("active"), Some(&HostValue::Integer(0)));
    assert_eq!(listed.get("finished"), Some(&HostValue::Integer(16)));

    let mut ordered_ids = ids.clone();
    ordered_ids.sort_by_key(|id| job_sequence(id));
    let oldest = ordered_ids[0].clone();
    let second_oldest = ordered_ids[1].clone();
    let newest_submit = submit_default(&runtime, &instance, "task 16");
    assert_eq!(
        newest_submit.get("ok"),
        Some(&HostValue::Bool(true)),
        "{newest_submit:?}"
    );
    let newest_id = host_string(&newest_submit, "subagent_id");
    let newest_record = wait_job_record(&runtime, job_id(&newest_submit), "newest subagent");
    assert_eq!(newest_record.state(), JobState::Succeeded);

    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(
        listed.get("count"),
        Some(&HostValue::Integer(16)),
        "{listed:?}"
    );
    let entries = host_array(&listed, "entries");
    assert_eq!(
        entries[0].get("subagent_id"),
        Some(&HostValue::String(second_oldest.clone())),
        "eviction must drop only the oldest terminal record"
    );
    assert_eq!(
        entries[15].get("subagent_id"),
        Some(&HostValue::String(newest_id.clone()))
    );
    let evicted = service_call(&runtime, &instance, id_arguments("status", &oldest));
    assert_failure(&evicted, "SUBAGENT_UNKNOWN", "evicted subagent status");
    expect_ok(block_on(runtime.stop_app(&instance)), "stop subagent app");
}

fn job_sequence(subagent_id: &str) -> u64 {
    let digits = subagent_id
        .strip_prefix("job:")
        .unwrap_or_else(|| panic!("subagent id `{subagent_id}` is not a job id"));
    digits
        .parse()
        .unwrap_or_else(|error| panic!("job id `{subagent_id}` is not numeric: {error}"))
}

#[test]
fn subagent_tracked_history_full_rejects_only_new_submissions_when_all_are_active() {
    let runtime = scripted_runtime_with_job_limits("unused", 20, 1);
    let instance = start_subagent_app(&runtime, Vec::new());
    let (blocker_id, blocker_handle) = blocker_job(&runtime, &instance);
    let mut ids = Vec::new();
    for index in 0..16 {
        let submit = submit_default(&runtime, &instance, &format!("active {index}"));
        let id = host_string(&submit, "subagent_id");
        wait_for_job_state(
            &runtime,
            job_id(&submit),
            JobState::Queued,
            "active subagent",
        );
        ids.push(id);
    }
    let full = submit_spec(&runtime, &instance, spec("overflow", DEFAULT_MODEL));
    assert_failure(&full, "SUBAGENT_HISTORY_FULL", "full tracked history");
    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(
        listed.get("count"),
        Some(&HostValue::Integer(16)),
        "{listed:?}"
    );
    assert_eq!(listed.get("active"), Some(&HostValue::Integer(16)));
    let status = service_call(&runtime, &instance, id_arguments("status", &ids[0]));
    assert_eq!(
        status.get("state"),
        Some(&HostValue::String("queued".to_owned()))
    );
    assert_eq!(runtime.cancel_job(&blocker_id), Ok(true));
    match block_on(blocker_handle.wait()) {
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::JobCancelled),
        Ok(record) => panic!("blocker job must be cancelled, got {}", record.state()),
    }
    expect_ok(block_on(runtime.stop_app(&instance)), "stop full app");
}

#[test]
fn subagent_fan_out_partial_failure_cancels_earlier_batch_jobs() {
    let runtime = scripted_runtime_with_job_limits("unused", 2, 1);
    let instance = start_subagent_app(&runtime, Vec::new());
    let (blocker_id, blocker_handle) = blocker_job(&runtime, &instance);
    let fan_out = HostValue::map([
        ("op".to_owned(), HostValue::String("fan_out".to_owned())),
        (
            "specs".to_owned(),
            HostValue::Array(vec![
                spec("first fan out", DEFAULT_MODEL),
                spec("second fan out", DEFAULT_MODEL),
            ]),
        ),
    ]);
    let reply = service_call(&runtime, &instance, fan_out);
    assert_failure(&reply, "JOB_FULL", "fan_out partial capacity");
    let detail = reply
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(HostValue::as_str)
        .unwrap_or("");
    assert!(
        detail.contains("fan_out.specs[2]"),
        "the failing spec index must be preserved: {reply:?}"
    );

    // The first submitted batch job must be cancelled best-effort and remain
    // absent from the subagent tracker.
    let jobs = expect_ok(runtime.list_jobs(&instance), "list host jobs after fan_out");
    let cancelled: Vec<&freya_runtime::JobSummary> = jobs
        .iter()
        .filter(|job| job.plugin_id().as_str() == SUBAGENT_ID && job.state() == JobState::Cancelled)
        .collect();
    assert_eq!(
        cancelled.len(),
        1,
        "the earlier fan_out submission must be cancelled: {jobs:?}"
    );
    let first_job = cancelled[0].job_id();
    assert_ne!(first_job, blocker_id);
    let record = expect_ok(runtime.job(&first_job), "cancelled fan_out job record");
    assert_eq!(record.state(), JobState::Cancelled);
    expect_err(
        block_on(runtime.wait_job(&first_job)),
        "cancelled fan_out job wait",
    );

    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(
        listed.get("count"),
        Some(&HostValue::Integer(0)),
        "{listed:?}"
    );
    let status = service_call(
        &runtime,
        &instance,
        id_arguments("status", &first_job.to_string()),
    );
    assert_failure(&status, "SUBAGENT_UNKNOWN", "partial fan_out status");

    assert_eq!(runtime.cancel_job(&blocker_id), Ok(true));
    match block_on(blocker_handle.wait()) {
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::JobCancelled),
        Ok(record) => panic!("blocker job must be cancelled, got {}", record.state()),
    }
    expect_ok(block_on(runtime.stop_app(&instance)), "stop fan_out app");
}

#[test]
fn subagent_host_job_capacity_full_preserves_records_and_maps_job_full() {
    let runtime = scripted_runtime_with_job_limits("unused", 1, 1);
    let instance = start_subagent_app(&runtime, Vec::new());
    let (blocker_id, blocker_handle) = blocker_job(&runtime, &instance);
    let limited = submit_spec(
        &runtime,
        &instance,
        spec("capacity rejected", DEFAULT_MODEL),
    );
    assert_failure(&limited, "JOB_FULL", "host capacity rejected");
    let listed = service_call(&runtime, &instance, empty_op("list"));
    assert_eq!(
        listed.get("count"),
        Some(&HostValue::Integer(0)),
        "{listed:?}"
    );
    assert_eq!(runtime.cancel_job(&blocker_id), Ok(true));
    match block_on(blocker_handle.wait()) {
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::JobCancelled),
        Ok(record) => panic!("blocker job must be cancelled, got {}", record.state()),
    }
    expect_ok(block_on(runtime.stop_app(&instance)), "stop capacity app");
}

#[test]
fn subagent_durable_job_facts_are_ordered_and_readable_after_stop_and_file_reopen() {
    let temp = TestDirectory::new("durable");
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = Arc::new(PromptGatedGenerator::new(gate.clone(), entered_tx));
    let runtime = Runtime::with_event_log(
        Provider::new(generator as Arc<dyn Generator>),
        Arc::new(expect_ok(
            EventLogService::open_file(temp.path(), EventLogLimits::default()),
            "open file log",
        )),
    );
    let instance = start_subagent_app(&runtime, Vec::new());
    let submit = submit_default(&runtime, &instance, "durable task");
    let succeeded_id = host_string(&submit, "subagent_id");
    let succeeded_job = job_id(&submit);
    let record = wait_job_record(&runtime, succeeded_job, "durable subagent");
    assert_eq!(record.state(), JobState::Succeeded);

    let cancel_submit = submit_default(&runtime, &instance, "cancel durable");
    let cancelled_id = host_string(&cancel_submit, "subagent_id");
    let cancelled_job = job_id(&cancel_submit);
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the gated provider was not entered: {error}"),
    }
    wait_for_job_state(
        &runtime,
        cancelled_job,
        JobState::Running,
        "running durable job",
    );
    assert_eq!(runtime.cancel_job(&cancelled_job), Ok(true));
    match block_on(runtime.wait_job(&cancelled_job)) {
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::JobCancelled),
        Ok(record) => panic!(
            "cancelled durable job must settle cancelled, got {}",
            record.state()
        ),
    }
    gate.open();
    expect_ok(block_on(runtime.stop_app(&instance)), "stop durable app");

    let succeeded_stream = expect_ok(EventStreamId::new(succeeded_id), "job stream id");
    let entries = expect_ok(
        runtime.read_events(&instance, &succeeded_stream, None, 16),
        "read succeeded job facts",
    );
    let transitions: Vec<(String, String, HostValue)> = entries
        .iter()
        .map(|entry| match entry.kind() {
            EventLogKind::WorkflowTransition(transition) => (
                transition.from().to_owned(),
                transition.to().to_owned(),
                transition.payload().clone(),
            ),
            other => panic!("expected workflow_transition job fact, got {other:?}"),
        })
        .collect();
    assert_eq!(
        transitions
            .iter()
            .map(|(from, to, _)| (from.as_str(), to.as_str()))
            .collect::<Vec<_>>(),
        [
            ("none", "queued"),
            ("queued", "running"),
            ("running", "succeeded")
        ]
    );
    assert_eq!(
        transitions[0].2.get("protocol"),
        Some(&HostValue::String("job/v1".to_owned()))
    );
    assert_eq!(
        transitions[0].2.get("plugin"),
        Some(&HostValue::String(SUBAGENT_ID.to_owned()))
    );
    assert_eq!(
        transitions[0].2.get("label"),
        Some(&HostValue::String("subagent: durable task".to_owned()))
    );
    assert_eq!(
        transitions[2]
            .2
            .get("result")
            .and_then(|result| result.get("text")),
        Some(&HostValue::String("durable answer".to_owned()))
    );

    let cancelled_stream = expect_ok(EventStreamId::new(cancelled_id), "cancelled stream id");
    let cancelled_entries = expect_ok(
        runtime.read_events(&instance, &cancelled_stream, None, 16),
        "read cancelled job facts",
    );
    let cancelled_transitions: Vec<(String, String)> = cancelled_entries
        .iter()
        .map(|entry| match entry.kind() {
            EventLogKind::WorkflowTransition(transition) => {
                (transition.from().to_owned(), transition.to().to_owned())
            }
            other => panic!("expected workflow_transition job fact, got {other:?}"),
        })
        .collect();
    assert_eq!(
        cancelled_transitions
            .iter()
            .map(|(from, to)| (from.as_str(), to.as_str()))
            .collect::<Vec<_>>(),
        [
            ("none", "queued"),
            ("queued", "running"),
            ("running", "cancelling"),
            ("cancelling", "cancelled")
        ]
    );
    drop(runtime);

    let reopened = Runtime::without_provider_with_event_log(Arc::new(expect_ok(
        EventLogService::open_file(temp.path(), EventLogLimits::default()),
        "reopen file log",
    )));
    let recovered = expect_ok(
        reopened.read_events(&instance, &succeeded_stream, None, 16),
        "read recovered succeeded facts",
    );
    assert_eq!(recovered.len(), 3);
    let recovered_cancelled = expect_ok(
        reopened.read_events(&instance, &cancelled_stream, None, 16),
        "read recovered cancelled facts",
    );
    assert_eq!(recovered_cancelled.len(), 4);
    let error = expect_err(reopened.job(&succeeded_job), "persisted job lookup");
    assert_eq!(error.code(), RuntimeErrorCode::JobNotFound);
    let error = expect_err(reopened.job(&cancelled_job), "persisted cancelled lookup");
    assert_eq!(error.code(), RuntimeErrorCode::JobNotFound);
}

#[test]
fn subagent_two_instances_stay_isolated_and_stop_cleans_jobs_and_stale_ids() {
    let runtime = scripted_runtime_with_job_limits("isolated answer", 4, 1);
    let first = start_subagent_app(&runtime, Vec::new());
    let second = start_subagent_app(&runtime, Vec::new());
    let first_submit = submit_default(&runtime, &first, "first instance");
    let first_id = host_string(&first_submit, "subagent_id");
    let first_record = wait_job_record(&runtime, job_id(&first_submit), "first instance job");
    assert_eq!(first_record.state(), JobState::Succeeded);

    let second_list = service_call(&runtime, &second, empty_op("list"));
    assert_eq!(
        second_list.get("count"),
        Some(&HostValue::Integer(0)),
        "{second_list:?}"
    );
    let cross_status = service_call(&runtime, &second, id_arguments("status", &first_id));
    assert_failure(&cross_status, "SUBAGENT_UNKNOWN", "cross-instance status");
    let cross_cancel = service_call(&runtime, &second, id_arguments("cancel", &first_id));
    assert_failure(&cross_cancel, "SUBAGENT_UNKNOWN", "cross-instance cancel");
    let cross_result = service_call(&runtime, &second, id_arguments("result", &first_id));
    assert_failure(&cross_result, "SUBAGENT_UNKNOWN", "cross-instance result");

    let second_submit = submit_default(&runtime, &second, "second instance");
    let second_record = wait_job_record(&runtime, job_id(&second_submit), "second instance job");
    assert_eq!(second_record.state(), JobState::Succeeded);
    let first_list = service_call(&runtime, &first, empty_op("list"));
    assert_eq!(
        first_list.get("count"),
        Some(&HostValue::Integer(1)),
        "{first_list:?}"
    );

    // A queued subagent is cancelled and removed when its instance stops.
    let (blocker_id, _blocker_handle) = blocker_job(&runtime, &first);
    let stopped_submit = submit_default(&runtime, &first, "stop me");
    let stopped_id = host_string(&stopped_submit, "subagent_id");
    let stopped_job = job_id(&stopped_submit);
    wait_for_job_state(
        &runtime,
        stopped_job,
        JobState::Queued,
        "stopped queued job",
    );
    let report = expect_ok(block_on(runtime.stop_app(&first)), "stop first instance");
    assert!(report.scope_closed());
    let gone = expect_err(runtime.job(&stopped_job), "stopped job record");
    assert_eq!(gone.code(), RuntimeErrorCode::JobNotFound);
    let gone_blocker = expect_err(runtime.job(&blocker_id), "stopped blocker record");
    assert_eq!(gone_blocker.code(), RuntimeErrorCode::JobNotFound);
    let stopped_error = match block_on(runtime.call_service(
        &first,
        SUBAGENT_ID,
        id_arguments("status", &stopped_id),
    )) {
        Ok(reply) => panic!("stopped instance service call must fail, got {reply:?}"),
        Err(error) => error,
    };
    assert!(matches!(
        stopped_error.code(),
        RuntimeErrorCode::InstanceNotFound | RuntimeErrorCode::InstanceStopped
    ));

    // A fresh activation in another instance rejects the stale id and keeps
    // its own records isolated.
    let stale_status = service_call(&runtime, &second, id_arguments("status", &stopped_id));
    assert_failure(&stale_status, "SUBAGENT_UNKNOWN", "stale subagent id");
    let second_after = service_call(&runtime, &second, empty_op("list"));
    assert_eq!(second_after.get("count"), Some(&HostValue::Integer(1)));
    let second_status = service_call(
        &runtime,
        &second,
        id_arguments("status", &host_string(&second_submit, "subagent_id")),
    );
    assert_eq!(
        second_status.get("state"),
        Some(&HostValue::String("succeeded".to_owned()))
    );
    expect_ok(block_on(runtime.stop_app(&second)), "stop second instance");
}
