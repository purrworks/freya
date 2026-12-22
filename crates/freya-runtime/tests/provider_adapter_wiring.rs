//! Wiring the configurable provider adapter seam into the runtime.
//!
//! These tests resolve a host provider/model selection through
//! `freya-capabilities` and pass the resulting real purr-kit `Provider` to the
//! unchanged `Runtime::new` door.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{block_on, expect_ok};
use freya_capabilities::{
    ProviderCatalog, ProviderConfig, ProviderSelection, ScriptedGenerator, ScriptedProviderAdapter,
};
use freya_runtime::Runtime;
use freya_runtime::{HostValue, LuaPackage, PackageSource};
use purr_kit::inference::Generator;

const APP_SOURCE: &str = r#"
freya.app.command("run", function(input)
    local reply = freya.llm.generate({
        prompt = input.prompt,
        model = "local/qwen2.5:7b"
    })
    return { text = reply.text, model = reply.model, finish = reply.finish }
end)
"#;

#[test]
fn a_catalog_resolved_provider_runs_a_lua_model_call() {
    let generator = Arc::new(expect_ok(ScriptedGenerator::with_text(
        "local/qwen2.5:7b",
        "selected provider answer",
    )));
    let adapter = expect_ok(ScriptedProviderAdapter::new(
        "local",
        Arc::clone(&generator) as Arc<dyn Generator>,
    ));
    let mut catalog = ProviderCatalog::new();
    expect_ok(catalog.register("local.ollama", Arc::new(adapter)));
    let selection = expect_ok(ProviderSelection::new("local.ollama", "qwen2.5:7b"));
    let configured = expect_ok(catalog.resolve(&ProviderConfig::new(selection)));
    assert_eq!(configured.provider_id(), "local.ollama");
    assert_eq!(configured.model().as_str(), "local/qwen2.5:7b");
    let model = configured.model().clone();

    let runtime = Runtime::new(configured.into_provider());
    let app = LuaPackage::new("lua.provider.app", "1.0.0").with_source(PackageSource::inline(
        APP_SOURCE,
        "@lua.provider.app/init.lua",
    ));
    let instance = expect_ok(block_on(runtime.start_app(app, Vec::new())));
    let mut input = BTreeMap::new();
    let _previous = input.insert(
        "prompt".to_owned(),
        HostValue::String("say hello".to_owned()),
    );
    let outcome = expect_ok(block_on(runtime.run(
        &instance,
        "run",
        HostValue::Map(input),
    )));
    assert_eq!(
        outcome.value().get("text"),
        Some(&HostValue::String("selected provider answer".to_owned()))
    );
    assert_eq!(
        outcome.value().get("model"),
        Some(&HostValue::String("local/qwen2.5:7b".to_owned()))
    );
    assert_eq!(
        outcome.value().get("finish"),
        Some(&HostValue::String("stop".to_owned()))
    );
    assert_eq!(generator.request_count(), 1);
    assert_eq!(generator.models(), vec![model]);

    let report = expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(report.scope_closed());
}
