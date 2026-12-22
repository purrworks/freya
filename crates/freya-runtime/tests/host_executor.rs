//! The runtime's Tokio host executor and the async tool entry point.
//!
//! These tests use the real `Runtime` path: one custom provider that proves a
//! Tokio reactor is present where the provider future runs, and one gated tool
//! that proves a pending `invoke_tool` call does not hold up other host work.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::Runtime;
use freya_runtime::{HostValue, LuaPackage, PackageSource};
use purr_kit::inference::{
    FinishReason, GenerateResponse, Generator, ModelRef, ModelRequest, Outcome, Stream,
};
use purr_kit::message::Message;
use purr_kit::{Error, ErrorKind};
use tokio::runtime::Runtime as TokioRuntime;

const APP_SOURCE: &str = r#"
freya.app.command("run", function(input)
    local reply = freya.llm.generate({ prompt = "hello", model = "scripted/model" })
    return { text = reply.text, model = reply.model }
end)
freya.app.command("fast", function(input)
    return { ok = true }
end)
"#;

const TOOL_SOURCE: &str = r#"
freya.tools.register({
    name = "gated",
    description = "A tool whose model call waits on a test gate",
    input_schema = { type = "object", properties = {} }
}, function(args)
    local reply = freya.llm.generate({ prompt = "gated", model = "scripted/model" })
    return { text = reply.text }
end)
"#;

#[derive(Default)]
struct ReactorGenerator {
    calls: AtomicUsize,
}

impl ReactorGenerator {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Generator for ReactorGenerator {
    fn generate<'life0, 'life1, 'async_trait>(
        &'life0 self,
        model: &'life1 ModelRef,
        _request: ModelRequest,
    ) -> Pin<Box<dyn Future<Output = purr_kit::Result<GenerateResponse>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let model = model.clone();
        Box::pin(async move {
            tokio::runtime::Handle::try_current().map_err(|error| {
                Error::new(
                    ErrorKind::Unavailable,
                    format!("the provider ran without a Tokio reactor: {error}"),
                )
            })?;
            tokio::task::yield_now().await;
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(GenerateResponse {
                model,
                message: Message::assistant("reactor answer"),
                finish: FinishReason::Stop,
                outcome: Outcome::default(),
                warnings: Vec::new(),
            })
        })
    }

    fn generate_stream<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _model: &'life1 ModelRef,
        _request: ModelRequest,
    ) -> Pin<Box<dyn Future<Output = purr_kit::Result<Box<dyn Stream>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async {
            Err(Error::new(
                ErrorKind::Unsupported,
                "this test provider does not stream",
            ))
        })
    }
}

fn host() -> TokioRuntime {
    match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => panic!("the test host runtime could not start: {error}"),
    }
}

fn grant_tool_call(
    runtime: &freya_runtime::RuntimeHandle,
    instance: &freya_runtime::AppInstanceId,
    plugin: &str,
) {
    let subject = match runtime.declare_plugin_capabilities(
        instance,
        plugin,
        freya_runtime::CapabilityDeclaration::new([freya_runtime::CapabilityRequest::ToolCall]),
    ) {
        Ok(subject) => subject,
        Err(error) => panic!("declaring the tool call capability failed: {error}"),
    };
    let _subject = subject;
    if let Err(error) = runtime.approve_plugin_capabilities(
        instance,
        plugin,
        [freya_runtime::CapabilityGrant::ToolCall],
    ) {
        panic!("approving the tool call capability failed: {error}");
    }
}

fn package(name: &str, source: &str, file: &'static str) -> LuaPackage {
    LuaPackage::new(name, "1.0.0").with_source(PackageSource::inline(source, file))
}

#[test]
fn the_runtime_runs_provider_futures_inside_the_tokio_host_executor() {
    let generator = Arc::new(ReactorGenerator::default());
    let runtime = Runtime::new(purr_kit::inference::Provider::new(
        Arc::clone(&generator) as Arc<dyn Generator>
    ));
    let session = host();
    let handle = runtime.handle();
    let app = package("lua.reactor", APP_SOURCE, "@lua.reactor/init.lua");

    let outcome = session.block_on(async {
        let instance = match handle.start_app(app, Vec::new()).await {
            Ok(instance) => instance,
            Err(error) => panic!("the app did not start: {error}"),
        };
        match handle.run(&instance, "run", HostValue::Null).await {
            Ok(outcome) => outcome,
            Err(error) => panic!("the run failed: {error}"),
        }
    });

    assert_eq!(
        outcome.value().get("text"),
        Some(&HostValue::String("reactor answer".to_owned()))
    );
    assert_eq!(
        generator.calls(),
        1,
        "the provider future must run once on the host executor"
    );
    drop(runtime);
}

#[test]
fn a_pending_tool_call_does_not_block_other_host_work() {
    let gate = ScriptedGate::new();
    let (entered, entered_signal) = mpsc::channel();
    let generator = match ScriptedGenerator::with_text("scripted/model", "gated answer") {
        Ok(generator) => Arc::new(generator.with_gate(gate.clone()).with_entry_signal(entered)),
        Err(error) => panic!("{error}"),
    };
    let runtime = Runtime::new(purr_kit::inference::Provider::new(generator));
    let session = host();
    let handle = runtime.handle();
    let app = package("lua.gated", APP_SOURCE, "@lua.gated/init.lua");
    let tool = package("lua.gated.tool", TOOL_SOURCE, "@lua.gated.tool/init.lua");

    let instance = session.block_on(async {
        match handle.start_app(app, vec![tool]).await {
            Ok(instance) => instance,
            Err(error) => panic!("the app did not start: {error}"),
        }
    });
    grant_tool_call(&handle, &instance, "lua.gated");

    let arguments = HostValue::Map(std::collections::BTreeMap::new());
    let invoke = {
        let handle = handle.clone();
        let instance = instance.clone();
        session.spawn(async move { handle.invoke_tool(&instance, "gated", arguments).await })
    };
    match entered_signal.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the gated tool never reached the provider: {error}"),
    }

    let fast = session.block_on(async {
        match tokio::time::timeout(
            Duration::from_secs(10),
            handle.run(&instance, "fast", HostValue::Null),
        )
        .await
        {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => panic!("the fast command failed: {error}"),
            Err(_) => panic!("the fast command waited behind the pending tool call"),
        }
    });
    assert_eq!(
        fast.value().get("ok"),
        Some(&HostValue::Bool(true)),
        "another host command must complete while the tool is pending"
    );

    gate.open();
    let value = session.block_on(async {
        match tokio::time::timeout(Duration::from_secs(10), invoke).await {
            Ok(Ok(Ok(value))) => value,
            Ok(Ok(Err(error))) => panic!("the gated tool failed: {error}"),
            Ok(Err(error)) => panic!("the gated tool task failed: {error}"),
            Err(_) => panic!("the gated tool never finished after the gate opened"),
        }
    });
    assert_eq!(
        value.get("text"),
        Some(&HostValue::String("gated answer".to_owned()))
    );
    drop(runtime);
}
