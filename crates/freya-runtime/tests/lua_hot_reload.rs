//! Runtime package hot reload contracts.
//!
//! These tests drive the public `RuntimeHandle` reload entry points and assert
//! the rules a reload exists to preserve: a new generation replaces registrations,
//! UI claims, action tokens, tools, services, events, hooks, jobs, interactions,
//! capabilities and assets atomically; old generation authority is revoked; a
//! failed or invalid reload leaves the previous generation serving; app-private
//! plugin reloads leave the app and siblings isolated; file packages re-read
//! changed manifests and modules through a fresh realm; committed reloads record
//! bounded durable facts.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    discover_packages, AppInstanceId, ApprovalDecision, BackendHookMode, BackendHookRequest,
    CallContext, CapabilityDeclaration, CapabilityGrant, CapabilityRequest, EventLogKind,
    EventLogLimits, EventLogService, HostValue, InteractionHandle, InteractionKind,
    InteractionPrompt, JobFailure, JobSpec, JobState, LuaPackage, PackageId, PackageInstallLimits,
    PackageKind, PackageReplacePolicy, PackageSource, PackageStore, PromptSectionRequest,
    RealmTrustMode, ReloadOutcome, Runtime, RuntimeError, RuntimeErrorCode, RuntimeHandle,
    UiActionRequest, UiActionToken, UiNode, UiSnapshot, UiTree,
};
use purr_kit::inference::Provider;

use common::{block_on, expect_ok as common_expect_ok};

const APP_ID: &str = "lua.reload.app";

const APP_V1: &str = r#"
local hits = 0
freya.events.on("reload.event", function()
    hits = hits + 1
end)
freya.app.command("event_hits", function()
    return { hits = hits }
end)
freya.app.command("probe", function()
    return { version = "one", only = "old" }
end)
freya.app.command("slow", function()
    return { slow = "one" }
end)
freya.context.register_service("reload.service", function()
    return { version = "one" }
end)
freya.prompt.register({ id = "app.section.one" }, function()
    return "one"
end)
freya.hooks.register({ name = "app.hook.one", mode = "observe" }, function() end)
freya.tools.register({
    name = "reload_echo",
    description = "Echo one",
    input_schema = { type = "object" }
}, function()
    return { version = "one" }
end)
freya.ui.view("app.main", { slot = "main", title = "App" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "label", text = "version one" },
            { type = "button", key = "bump", label = "Bump", action = "bump" }
        }
    }
end)
freya.ui.action("app.main", "bump", function()
    return { bumped = "one" }
end)
"#;

const APP_V2: &str = r#"
local hits = 0
freya.events.on("reload.event", function()
    hits = hits + 1
end)
freya.app.command("event_hits", function()
    return { hits = hits }
end)
freya.app.command("probe", function()
    return { version = "two" }
end)
freya.context.register_service("reload.service", function()
    return { version = "two" }
end)
freya.prompt.register({ id = "app.section.two" }, function()
    return "two"
end)
freya.hooks.register({ name = "app.hook.two", mode = "observe" }, function() end)
freya.tools.register({
    name = "reload_echo",
    description = "Echo two",
    input_schema = { type = "object" }
}, function()
    return { version = "two" }
end)
freya.ui.view("app.main", { slot = "main", title = "App" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "label", text = "version two" },
            { type = "button", key = "bump", label = "Bump", action = "bump" }
        }
    }
end)
freya.ui.action("app.main", "bump", function()
    return { bumped = "two" }
end)
"#;

fn app(version: &str, source: &str) -> LuaPackage {
    LuaPackage::new(APP_ID, version)
        .provide("reload.service")
        .with_source(PackageSource::inline(
            source,
            format!("@{APP_ID}/{version}/init.lua"),
        ))
}

fn expect_err<T, E: std::fmt::Display>(result: Result<T, E>) -> E {
    match result {
        Ok(_) => panic!("expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_code<T>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
    label: &str,
) -> RuntimeError {
    let error = expect_err(result);
    assert_eq!(error.code(), code, "{label}: unexpected error: {error}");
    assert!(!error.message().is_empty(), "{label}: empty message");
    error
}

fn collect_texts(node: &UiNode, texts: &mut Vec<String>) {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                collect_texts(child, texts);
            }
        }
        UiNode::Text { text, .. } => texts.push(text.clone()),
        UiNode::Button { label, .. } => texts.push(format!("button:{label}")),
        UiNode::TextInput { label, .. } => texts.push(format!("input:{label}")),
        UiNode::Select { label, .. } => texts.push(format!("select:{label}")),
        UiNode::Checkbox { label, .. } => texts.push(format!("checkbox:{label}")),
        UiNode::Image { .. } | UiNode::Spacer { .. } | UiNode::Divider { .. } => {}
    }
}

fn view_texts(tree: &UiTree) -> Vec<String> {
    let mut texts = Vec::new();
    collect_texts(tree.root(), &mut texts);
    texts
}

fn first_action(tree: &UiTree) -> UiActionToken {
    fn walk(node: &UiNode) -> Option<UiActionToken> {
        match node {
            UiNode::Column { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Panel { children, .. }
            | UiNode::Scroll { children, .. } => children.iter().find_map(walk),
            UiNode::Button { action, .. }
            | UiNode::TextInput { action, .. }
            | UiNode::Select { action, .. }
            | UiNode::Checkbox { action, .. } => Some(*action),
            UiNode::Spacer { .. }
            | UiNode::Divider { .. }
            | UiNode::Text { .. }
            | UiNode::Image { .. } => None,
        }
    }
    walk(tree.root()).unwrap_or_else(|| panic!("the view tree has no action node"))
}

fn snapshot(runtime: &Runtime, instance: &AppInstanceId) -> UiSnapshot {
    expect_ok(runtime.ui_snapshot(instance), "ui_snapshot")
}

fn dispatch(
    runtime: &Runtime,
    token: UiActionToken,
    values: HostValue,
) -> Result<(), RuntimeError> {
    block_on(runtime.dispatch_ui_action(UiActionRequest::new(token, values)))
}

fn app_context(runtime: &Runtime, instance: &AppInstanceId, plugin: &str) -> CallContext {
    let subject = expect_ok(
        runtime.capability_subject(instance, plugin),
        "app context subject",
    );
    CallContext::new()
        .with_app(APP_ID)
        .with_instance(instance.as_str())
        .with_plugin(plugin)
        .with_activation_generation(subject.generation().to_string())
}

fn approval_prompt(title: &str) -> InteractionPrompt {
    match InteractionPrompt::new(InteractionKind::Approval, title, HostValue::Null) {
        Ok(prompt) => prompt,
        Err(error) => panic!("test prompt must be valid: {error}"),
    }
}

fn scripted_runtime() -> Runtime {
    let generator = match ScriptedGenerator::with_text("scripted/model", "answer") {
        Ok(generator) => generator,
        Err(error) => panic!("the scripted generator must be valid: {error}"),
    };
    Runtime::new(Provider::new(Arc::new(generator)))
}

#[test]
fn reloading_an_app_replaces_every_generation_bound_surface() {
    let runtime = Runtime::without_provider();
    let instance = expect_ok(
        block_on(runtime.start_app(app("1.0.0", APP_V1), Vec::new())),
        "start app",
    );
    let initial = snapshot(&runtime, &instance);
    let initial_revision = initial.revision();
    assert!(initial_revision >= 1);
    assert_eq!(
        view_texts(initial.views()[0].tree()),
        vec!["version one", "button:Bump"]
    );
    let old_token = first_action(initial.views()[0].tree());
    let probe = expect_ok(
        block_on(runtime.run(&instance, "probe", HostValue::Null)),
        "run probe",
    );
    assert_eq!(
        probe.value().get("version"),
        Some(&HostValue::String("one".to_owned()))
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.call_service(&instance, "reload.service", HostValue::Null)),
            "service one"
        )
        .get("version"),
        Some(&HostValue::String("one".to_owned()))
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.emit(&instance, "reload.event", HostValue::Null)),
            "emit one"
        ),
        1
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&instance, "event_hits", HostValue::Null)),
            "event hits one"
        )
        .value()
        .get("hits"),
        Some(&HostValue::Integer(1))
    );
    let definitions = expect_ok(runtime.tool_definitions(&instance), "tools before reload");
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].name.as_str(), "reload_echo");
    let prompt_before = expect_ok(
        block_on(
            runtime.collect_prompt_sections(&instance, PromptSectionRequest::new(HostValue::Null)),
        ),
        "prompt before reload",
    );
    assert_eq!(prompt_before.sections().len(), 1);
    assert_eq!(prompt_before.sections()[0].id(), "app.section.one");
    assert_eq!(
        expect_ok(
            block_on(runtime.invoke_backend_hook(
                &instance,
                BackendHookRequest::new("app.hook.one", BackendHookMode::Observe, HostValue::Null),
            )),
            "old hook"
        )
        .invoked(),
        1
    );

    let outcome: ReloadOutcome = expect_ok(
        block_on(runtime.reload_app(&instance, app("2.0.0", APP_V2))),
        "reload_app",
    );
    assert_eq!(outcome.instance(), &instance);
    assert_eq!(outcome.plugin_id().as_str(), APP_ID);
    assert!(outcome.is_app());
    assert_eq!(outcome.previous_version().as_str(), "1.0.0");
    assert_eq!(outcome.version().as_str(), "2.0.0");
    assert_ne!(outcome.previous_generation(), outcome.generation());
    assert!(outcome.drain_clean());

    let after = snapshot(&runtime, &instance);
    assert!(after.revision() > initial_revision);
    assert_eq!(after.views().len(), 1);
    assert_eq!(after.views()[0].contribution_id().as_str(), "app.main");
    assert_eq!(
        view_texts(after.views()[0].tree()),
        vec!["version two", "button:Bump"]
    );
    let new_token = first_action(after.views()[0].tree());
    assert_ne!(old_token, new_token);
    expect_code(
        dispatch(&runtime, old_token, HostValue::Null),
        RuntimeErrorCode::UiActionRejected,
        "old action token after reload",
    );
    expect_ok(
        dispatch(&runtime, new_token, HostValue::Null),
        "reloaded action token",
    );

    let probe_after = expect_ok(
        block_on(runtime.run(&instance, "probe", HostValue::Null)),
        "run probe",
    );
    assert_eq!(
        probe_after.value().get("version"),
        Some(&HostValue::String("two".to_owned()))
    );
    let stale_command = expect_err(block_on(runtime.run(&instance, "slow", HostValue::Null)));
    assert_eq!(stale_command.code(), RuntimeErrorCode::LuaFailed);
    assert_eq!(
        expect_ok(
            block_on(runtime.call_service(&instance, "reload.service", HostValue::Null)),
            "service two"
        )
        .get("version"),
        Some(&HostValue::String("two".to_owned()))
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.emit(&instance, "reload.event", HostValue::Null)),
            "emit two"
        ),
        1,
        "the old generation event subscription must be gone"
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&instance, "event_hits", HostValue::Null)),
            "event hits two"
        )
        .value()
        .get("hits"),
        Some(&HostValue::Integer(1)),
        "the new generation owns its own event counter"
    );
    let definitions_after = expect_ok(runtime.tool_definitions(&instance), "tools after reload");
    assert_eq!(definitions_after.len(), 1);
    assert_eq!(definitions_after[0].name.as_str(), "reload_echo");
    assert_eq!(definitions_after[0].description, "Echo two");
    let prompt_after = expect_ok(
        block_on(
            runtime.collect_prompt_sections(&instance, PromptSectionRequest::new(HostValue::Null)),
        ),
        "prompt after reload",
    );
    assert_eq!(prompt_after.sections().len(), 1);
    assert_eq!(prompt_after.sections()[0].id(), "app.section.two");
    assert_eq!(prompt_after.sections()[0].text(), "two");
    assert_eq!(
        expect_ok(
            block_on(runtime.invoke_backend_hook(
                &instance,
                BackendHookRequest::new("app.hook.one", BackendHookMode::Observe, HostValue::Null),
            )),
            "old hook after reload"
        )
        .invoked(),
        0
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.invoke_backend_hook(
                &instance,
                BackendHookRequest::new("app.hook.two", BackendHookMode::Observe, HostValue::Null),
            )),
            "new hook"
        )
        .invoked(),
        1
    );

    let _stop = expect_ok(block_on(runtime.stop_app(&instance)), "stop reloaded app");
}

#[test]
fn reloading_an_app_cancels_old_runs_and_revokes_old_jobs_interactions_capabilities_and_assets() {
    let runtime = scripted_runtime();
    let instance = expect_ok(
        block_on(runtime.start_app(app("1.0.0", APP_V1), Vec::new())),
        "start app",
    );
    let context = app_context(&runtime, &instance, APP_ID);
    let old_subject = expect_ok(
        runtime.capability_subject(&instance, APP_ID),
        "subject before",
    );
    let _declared = expect_ok(
        runtime.declare_plugin_capabilities(
            &instance,
            APP_ID,
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        "declare model capability",
    );
    let _approved = expect_ok(
        runtime.approve_plugin_capabilities(&instance, APP_ID, [CapabilityGrant::Model]),
        "approve model capability",
    );
    let pixels = match freya_runtime::UiAssetPixels::from_rgba(1, 1, vec![7, 7, 7, 7]) {
        Ok(pixels) => pixels,
        Err(error) => panic!("valid pixels: {error}"),
    };
    let old_asset = expect_ok(
        runtime.register_local_ui_asset(&instance, APP_ID, "logo", pixels.clone()),
        "register asset before reload",
    );
    let interaction: InteractionHandle = expect_ok(
        runtime.request_interaction(&context, approval_prompt("before reload")),
        "request pending interaction",
    );
    let spec = expect_ok(JobSpec::new("reload-job", HostValue::Null), "job spec");
    let job = expect_ok(
        runtime.submit_job(&instance, APP_ID, spec, |_context, _input| {
            Box::pin(std::future::pending::<
                Result<HostValue, freya_runtime::JobFailure>,
            >())
        }),
        "submit job before reload",
    );
    let job_id = job.job_id();
    let run = expect_ok(
        runtime.start_run(&instance, "slow", HostValue::Null),
        "start run",
    );
    let run_id = run.id().clone();
    assert!(runtime.is_run_active(&run_id));

    let outcome = expect_ok(
        block_on(runtime.reload_app(&instance, app("2.0.0", APP_V2))),
        "reload app",
    );
    assert_ne!(outcome.previous_generation(), outcome.generation());

    let cancelled_run = expect_err(block_on(run.wait()));
    assert_eq!(cancelled_run.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));
    let cancelled_interaction = expect_err(block_on(interaction.wait()));
    assert_eq!(
        cancelled_interaction.code(),
        RuntimeErrorCode::InteractionCancelled
    );
    assert!(expect_ok(
        runtime.pending_interactions(&instance),
        "pending interactions"
    )
    .is_empty());
    let cancelled_job = expect_err(block_on(job.wait()));
    assert_eq!(cancelled_job.code(), RuntimeErrorCode::JobCancelled);
    expect_code(
        runtime.job(&job_id),
        RuntimeErrorCode::JobNotFound,
        "old job record after reload",
    );
    assert!(expect_ok(runtime.list_jobs(&instance), "jobs after reload").is_empty());

    let new_subject = expect_ok(
        runtime.capability_subject(&instance, APP_ID),
        "subject after",
    );
    assert_ne!(old_subject.generation(), new_subject.generation());
    assert!(expect_ok(
        runtime.effective_plugin_capabilities(&instance, APP_ID),
        "effective grants after reload",
    )
    .is_empty());
    let _declared_after = expect_ok(
        runtime.declare_plugin_capabilities(
            &instance,
            APP_ID,
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        "declare model capability after reload",
    );
    let _approved_after = expect_ok(
        runtime.approve_plugin_capabilities(&instance, APP_ID, [CapabilityGrant::Model]),
        "approve model capability after reload",
    );
    let new_asset = expect_ok(
        runtime.register_local_ui_asset(&instance, APP_ID, "logo", pixels),
        "register the same asset name in the new generation",
    );
    assert_ne!(old_asset, new_asset);

    let _stop = expect_ok(block_on(runtime.stop_app(&instance)), "stop reloaded app");
}

#[test]
fn reloading_a_private_plugin_switches_its_authority_and_refreshes_peer_tokens() {
    let runtime = Runtime::without_provider();
    let app_package = LuaPackage::new(APP_ID, "1.0.0")
        .require("plugin.service")
        .with_source(PackageSource::inline(
            r#"
            freya.ui.view("app.main", { slot = "main", title = "App" }, function()
                return {
                    type = "column",
                    key = "root",
                    children = {
                        { type = "text", key = "app", text = "app stable" },
                        { type = "button", key = "app_action", label = "App", action = "go" }
                    }
                }
            end)
            freya.ui.action("app.main", "go", function()
                return { app = true }
            end)
            "#,
            "@lua.reload.app/init.lua",
        ));
    let plugin_v1 = LuaPackage::new("lua.reload.plugin", "1.0.0")
        .provide("plugin.service")
        .with_source(PackageSource::inline(
            r#"
            freya.context.register_service("plugin.service", function()
                return { version = "one" }
            end)
            freya.prompt.register({ id = "plugin.section" }, function()
                return "plugin one"
            end)
            freya.tools.register({
                name = "plugin_echo",
                description = "Plugin echo one",
                input_schema = { type = "object" }
            }, function()
                return { version = "one" }
            end)
            freya.ui.view("plugin.panel", { slot = "panel", title = "Panel" }, function()
                return {
                    type = "column",
                    key = "root",
                    children = {
                        { type = "text", key = "panel", text = "panel one" },
                        { type = "button", key = "panel_action", label = "Panel", action = "go" }
                    }
                }
            end)
            freya.ui.action("plugin.panel", "go", function()
                return { plugin = "one" }
            end)
            "#,
            "@lua.reload.plugin/one/init.lua",
        ));
    let plugin_v2 = LuaPackage::new("lua.reload.plugin", "2.0.0")
        .provide("plugin.service")
        .with_source(PackageSource::inline(
            r#"
            freya.context.register_service("plugin.service", function()
                return { version = "two" }
            end)
            freya.prompt.register({ id = "plugin.section" }, function()
                return "plugin two"
            end)
            freya.tools.register({
                name = "plugin_echo",
                description = "Plugin echo two",
                input_schema = { type = "object" }
            }, function()
                return { version = "two" }
            end)
            freya.ui.view("plugin.panel", { slot = "panel", title = "Panel" }, function()
                return {
                    type = "column",
                    key = "root",
                    children = {
                        { type = "text", key = "panel", text = "panel two" },
                        { type = "button", key = "panel_action", label = "Panel", action = "go" }
                    }
                }
            end)
            freya.ui.action("plugin.panel", "go", function()
                return { plugin = "two" }
            end)
            "#,
            "@lua.reload.plugin/two/init.lua",
        ));
    let instance = expect_ok(
        block_on(runtime.start_app(app_package, vec![plugin_v1])),
        "start app with plugin",
    );
    let before = snapshot(&runtime, &instance);
    assert_eq!(before.views().len(), 2);
    let before_revision = before.revision();
    let app_view = before
        .views()
        .iter()
        .find(|view| view.contribution_id().as_str() == "app.main")
        .unwrap_or_else(|| panic!("app view missing"));
    let plugin_view = before
        .views()
        .iter()
        .find(|view| view.contribution_id().as_str() == "plugin.panel")
        .unwrap_or_else(|| panic!("plugin view missing"));
    let old_app_token = first_action(app_view.tree());
    let old_plugin_token = first_action(plugin_view.tree());
    assert_eq!(
        view_texts(plugin_view.tree()),
        vec!["panel one", "button:Panel"]
    );
    let plugin_context = app_context(&runtime, &instance, "lua.reload.plugin");
    let old_subject = expect_ok(
        runtime.capability_subject(&instance, "lua.reload.plugin"),
        "plugin subject before reload",
    );
    let _declared = expect_ok(
        runtime.declare_plugin_capabilities(
            &instance,
            "lua.reload.plugin",
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        "declare plugin capability",
    );
    let _approved = expect_ok(
        runtime.approve_plugin_capabilities(
            &instance,
            "lua.reload.plugin",
            [CapabilityGrant::Model],
        ),
        "approve plugin capability",
    );
    let pixels = match freya_runtime::UiAssetPixels::from_rgba(1, 1, vec![9, 9, 9, 9]) {
        Ok(pixels) => pixels,
        Err(error) => panic!("valid pixels: {error}"),
    };
    let old_asset = expect_ok(
        runtime.register_local_ui_asset(
            &instance,
            "lua.reload.plugin",
            "panel_logo",
            pixels.clone(),
        ),
        "register plugin asset",
    );
    let pending_interaction = expect_ok(
        runtime.request_interaction(&plugin_context, approval_prompt("plugin before reload")),
        "plugin pending interaction",
    );
    let job_spec = expect_ok(
        JobSpec::new("plugin-job", HostValue::Null),
        "plugin job spec",
    );
    let pending_job = expect_ok(
        runtime.submit_job(
            &instance,
            "lua.reload.plugin",
            job_spec,
            |_context, _input| {
                Box::pin(std::future::pending::<
                    Result<HostValue, freya_runtime::JobFailure>,
                >())
            },
        ),
        "plugin pending job",
    );
    let pending_job_id = pending_job.job_id();

    let outcome = expect_ok(
        block_on(runtime.reload_plugin(&instance, plugin_v2.clone())),
        "reload_plugin",
    );
    assert!(!outcome.is_app());
    assert_eq!(outcome.plugin_id().as_str(), "lua.reload.plugin");
    assert_eq!(outcome.previous_version().as_str(), "1.0.0");
    assert_eq!(outcome.version().as_str(), "2.0.0");
    assert_ne!(outcome.previous_generation(), outcome.generation());
    let cancelled_interaction = expect_err(block_on(pending_interaction.wait()));
    assert_eq!(
        cancelled_interaction.code(),
        RuntimeErrorCode::InteractionCancelled
    );
    assert!(expect_ok(
        runtime.pending_interactions(&instance),
        "plugin pending interactions"
    )
    .is_empty());
    let cancelled_job = expect_err(block_on(pending_job.wait()));
    assert_eq!(cancelled_job.code(), RuntimeErrorCode::JobCancelled);
    expect_code(
        runtime.job(&pending_job_id),
        RuntimeErrorCode::JobNotFound,
        "old plugin job record after reload",
    );
    let new_subject = expect_ok(
        runtime.capability_subject(&instance, "lua.reload.plugin"),
        "plugin subject after reload",
    );
    assert_ne!(old_subject.generation(), new_subject.generation());
    assert!(expect_ok(
        runtime.effective_plugin_capabilities(&instance, "lua.reload.plugin"),
        "plugin grants after reload",
    )
    .is_empty());
    let _declared_after = expect_ok(
        runtime.declare_plugin_capabilities(
            &instance,
            "lua.reload.plugin",
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        "declare plugin capability after reload",
    );
    let _approved_after = expect_ok(
        runtime.approve_plugin_capabilities(
            &instance,
            "lua.reload.plugin",
            [CapabilityGrant::Model],
        ),
        "approve plugin capability after reload",
    );
    let new_asset = expect_ok(
        runtime.register_local_ui_asset(&instance, "lua.reload.plugin", "panel_logo", pixels),
        "register plugin asset after reload",
    );
    assert_ne!(old_asset, new_asset);
    let new_spec = expect_ok(
        JobSpec::new("plugin-job-new", HostValue::Null),
        "new plugin job spec",
    );
    let new_job = expect_ok(
        runtime.submit_job(
            &instance,
            "lua.reload.plugin",
            new_spec,
            |_context, _input| {
                Box::pin(async { Ok(HostValue::String("new plugin result".to_owned())) })
            },
        ),
        "new plugin job after reload",
    );
    let new_record = expect_ok(block_on(new_job.wait()), "new plugin job wait");
    assert_eq!(new_record.state(), freya_runtime::JobState::Succeeded);

    let after = snapshot(&runtime, &instance);
    assert!(after.revision() > before_revision);
    assert_eq!(after.views().len(), 2);
    let app_after = after
        .views()
        .iter()
        .find(|view| view.contribution_id().as_str() == "app.main")
        .unwrap_or_else(|| panic!("app view missing after reload"));
    let plugin_after = after
        .views()
        .iter()
        .find(|view| view.contribution_id().as_str() == "plugin.panel")
        .unwrap_or_else(|| panic!("plugin view missing after reload"));
    assert_eq!(
        view_texts(app_after.tree()),
        vec!["app stable", "button:App"]
    );
    assert_eq!(
        view_texts(plugin_after.tree()),
        vec!["panel two", "button:Panel"]
    );
    let new_app_token = first_action(app_after.tree());
    let new_plugin_token = first_action(plugin_after.tree());
    assert_ne!(
        old_app_token, new_app_token,
        "peer tokens refresh to the new revision"
    );
    expect_code(
        dispatch(&runtime, old_app_token, HostValue::Null),
        RuntimeErrorCode::UiActionRejected,
        "stale peer token after plugin reload",
    );
    expect_code(
        dispatch(&runtime, old_plugin_token, HostValue::Null),
        RuntimeErrorCode::UiActionRejected,
        "old plugin token after reload",
    );
    expect_ok(
        dispatch(&runtime, new_app_token, HostValue::Null),
        "peer app action",
    );
    let rendered = snapshot(&runtime, &instance);
    let rendered_plugin = rendered
        .views()
        .iter()
        .find(|view| view.contribution_id().as_str() == "plugin.panel")
        .unwrap_or_else(|| panic!("plugin view missing after peer action"));
    let refreshed_plugin_token = first_action(rendered_plugin.tree());
    assert_ne!(new_plugin_token, refreshed_plugin_token);
    expect_ok(
        dispatch(&runtime, refreshed_plugin_token, HostValue::Null),
        "new plugin action",
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.call_service(&instance, "plugin.service", HostValue::Null)),
            "plugin service after reload"
        )
        .get("version"),
        Some(&HostValue::String("two".to_owned()))
    );
    let definitions = expect_ok(
        runtime.tool_definitions(&instance),
        "tools after plugin reload",
    );
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].name.as_str(), "plugin_echo");
    assert_eq!(definitions[0].description, "Plugin echo two");
    let prompt = expect_ok(
        block_on(
            runtime.collect_prompt_sections(&instance, PromptSectionRequest::new(HostValue::Null)),
        ),
        "prompt after plugin reload",
    );
    assert_eq!(prompt.sections().len(), 1);
    assert_eq!(prompt.sections()[0].text(), "plugin two");

    let before_bad_reload = snapshot(&runtime, &instance);
    let bad_plugin = LuaPackage::new("lua.reload.plugin", "3.0.0")
        .provide("plugin.service")
        .with_source(PackageSource::inline(
            r#"
            freya.ui.view("plugin.private_main", { slot = "main", title = "Bad" }, function()
                return { type = "text", key = "bad", text = "must not publish" }
            end)
            "#,
            "@lua.reload.plugin/bad/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_plugin(&instance, bad_plugin)),
        RuntimeErrorCode::InvalidArgument,
        "private plugin main slot policy rejection",
    );
    let after_bad_reload = snapshot(&runtime, &instance);
    assert_eq!(after_bad_reload.revision(), before_bad_reload.revision());
    assert_eq!(after_bad_reload.views().len(), 2);
    let surviving_plugin = after_bad_reload
        .views()
        .iter()
        .find(|view| view.contribution_id().as_str() == "plugin.panel")
        .unwrap_or_else(|| panic!("plugin view missing after rejected reload"));
    assert_eq!(
        view_texts(surviving_plugin.tree()),
        vec!["panel two", "button:Panel"]
    );

    let partial = LuaPackage::new("lua.reload.plugin", "3.0.0")
        .provide("plugin.service")
        .with_source(PackageSource::inline(
            r#"
            freya.ui.view("plugin.panel", { slot = "panel", title = "Panel" }, function()
                return { type = "text", key = "leak", text = "leaked staged view" }
            end)
            freya.context.register_service("plugin.undeclared", function()
                return { leaked = true }
            end)
            "#,
            "@lua.reload.plugin/partial/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_plugin(&instance, partial)),
        RuntimeErrorCode::ReloadRejected,
        "activation failure after staging a replacement UI claim",
    );
    let after_partial = snapshot(&runtime, &instance);
    assert_eq!(after_partial.revision(), before_bad_reload.revision());
    assert_eq!(after_partial.views().len(), 2);
    let surviving_after_partial = after_partial
        .views()
        .iter()
        .find(|view| view.contribution_id().as_str() == "plugin.panel")
        .unwrap_or_else(|| panic!("plugin view missing after failed staged activation"));
    assert_eq!(
        view_texts(surviving_after_partial.tree()),
        vec!["panel two", "button:Panel"]
    );
    let recovered = expect_ok(
        block_on(runtime.reload_plugin(&instance, plugin_v2.clone())),
        "reload after a rolled back staged claim",
    );
    assert_eq!(recovered.version().as_str(), "2.0.0");
    assert_eq!(snapshot(&runtime, &instance).views().len(), 2);

    let unknown =
        LuaPackage::new("lua.reload.missing", "1.0.0").with_source(PackageSource::inline(
            "freya.app.command('noop', function() return true end)",
            "@lua.reload.missing/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_plugin(&instance, unknown)),
        RuntimeErrorCode::ReloadRejected,
        "reload unknown plugin",
    );
    expect_code(
        block_on(runtime.reload_plugin(&instance, app("1.0.0", APP_V1))),
        RuntimeErrorCode::ReloadRejected,
        "reload app package as plugin",
    );
    expect_code(
        block_on(runtime.reload_app(&instance, plugin_v2)),
        RuntimeErrorCode::ReloadRejected,
        "replace app with a plugin package",
    );
    let _stop = expect_ok(
        block_on(runtime.stop_app(&instance)),
        "stop app after plugin reload",
    );
}

#[test]
fn reloading_an_app_with_changed_view_ids_replaces_committed_contributions() {
    let runtime = Runtime::without_provider();
    let app_id = "lua.reload.views.app";
    let v1 = LuaPackage::new(app_id, "1.0.0").with_source(PackageSource::inline(
        r#"
        freya.ui.view("old.main", { slot = "main", title = "Old" }, function()
            return {
                type = "column",
                key = "root",
                children = {
                    { type = "text", key = "label", text = "old view" },
                    { type = "button", key = "go", label = "Old", action = "go" }
                }
            }
        end)
        freya.ui.action("old.main", "go", function()
            return { view = "old" }
        end)
        "#,
        "@lua.reload.views.app/one/init.lua",
    ));
    let v2 = LuaPackage::new(app_id, "2.0.0").with_source(PackageSource::inline(
        r#"
        freya.ui.view("new.main", { slot = "main", title = "New" }, function()
            return {
                type = "column",
                key = "root",
                children = {
                    { type = "text", key = "label", text = "new view" },
                    { type = "button", key = "go", label = "New", action = "go" }
                }
            }
        end)
        freya.ui.action("new.main", "go", function()
            return { view = "new" }
        end)
        "#,
        "@lua.reload.views.app/two/init.lua",
    ));
    let instance = expect_ok(
        block_on(runtime.start_app(v1, Vec::new())),
        "start views app",
    );
    let before = snapshot(&runtime, &instance);
    assert_eq!(before.views().len(), 1);
    assert_eq!(before.views()[0].contribution_id().as_str(), "old.main");
    let old_token = first_action(before.views()[0].tree());

    let _outcome = expect_ok(
        block_on(runtime.reload_app(&instance, v2)),
        "reload views app",
    );
    let after = snapshot(&runtime, &instance);
    assert!(after.revision() > before.revision());
    assert_eq!(after.views().len(), 1);
    assert_eq!(after.views()[0].contribution_id().as_str(), "new.main");
    assert_eq!(
        view_texts(after.views()[0].tree()),
        vec!["new view", "button:New"]
    );
    expect_code(
        dispatch(&runtime, old_token, HostValue::Null),
        RuntimeErrorCode::UiActionRejected,
        "removed contribution token",
    );
    let new_token = first_action(after.views()[0].tree());
    expect_ok(
        dispatch(&runtime, new_token, HostValue::Null),
        "new view action",
    );
    assert_eq!(
        snapshot(&runtime, &instance).views()[0]
            .contribution_id()
            .as_str(),
        "new.main"
    );
    let _stop = expect_ok(block_on(runtime.stop_app(&instance)), "stop views app");
}

#[test]
fn a_failed_reload_keeps_the_old_generation_serving_every_surface() {
    let runtime = scripted_runtime();
    let instance = expect_ok(
        block_on(runtime.start_app(app("1.0.0", APP_V1), Vec::new())),
        "start app",
    );
    let context = app_context(&runtime, &instance, APP_ID);
    let before = snapshot(&runtime, &instance);
    let before_revision = before.revision();
    let old_token = first_action(before.views()[0].tree());
    let interaction = expect_ok(
        runtime.request_interaction(&context, approval_prompt("survives failed reload")),
        "pending interaction before failed reload",
    );
    let request_id = interaction.request_id();
    let spec = expect_ok(JobSpec::new("survivor", HostValue::Null), "job spec");
    let job = expect_ok(
        runtime.submit_job(&instance, APP_ID, spec, |_context, _input| {
            Box::pin(std::future::pending::<
                Result<HostValue, freya_runtime::JobFailure>,
            >())
        }),
        "submit job before failed reload",
    );
    let job_id = job.job_id();
    let _declared = expect_ok(
        runtime.declare_plugin_capabilities(
            &instance,
            APP_ID,
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        "declare capability",
    );
    let _approved = expect_ok(
        runtime.approve_plugin_capabilities(&instance, APP_ID, [CapabilityGrant::Model]),
        "approve capability",
    );
    let pixels = match freya_runtime::UiAssetPixels::from_rgba(1, 1, vec![3, 3, 3, 3]) {
        Ok(pixels) => pixels,
        Err(error) => panic!("valid pixels: {error}"),
    };
    let old_asset = expect_ok(
        runtime.register_local_ui_asset(&instance, APP_ID, "logo", pixels.clone()),
        "register asset",
    );

    let broken = LuaPackage::new(APP_ID, "2.0.0").with_source(PackageSource::inline(
        "freya.app.command('probe', function() return { version = 'broken' } end)\nerror('load exploded')\n",
        "@lua.reload.app/broken/init.lua",
    ));
    let failed = expect_code(
        block_on(runtime.reload_app(&instance, broken)),
        RuntimeErrorCode::LuaFailed,
        "load callback failure rollback",
    );
    assert!(
        failed.message().contains("load exploded"),
        "the failed reload must retain the Lua load failure detail: {failed}"
    );

    let after = snapshot(&runtime, &instance);
    assert_eq!(
        after.revision(),
        before_revision,
        "a failed reload publishes nothing"
    );
    assert_eq!(
        view_texts(after.views()[0].tree()),
        vec!["version one", "button:Bump"]
    );
    expect_ok(
        dispatch(&runtime, old_token, HostValue::Null),
        "old token still valid",
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&instance, "probe", HostValue::Null)),
            "run probe"
        )
        .value()
        .get("version"),
        Some(&HostValue::String("one".to_owned()))
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.call_service(&instance, "reload.service", HostValue::Null)),
            "call service",
        )
        .get("version"),
        Some(&HostValue::String("one".to_owned()))
    );
    let definitions = expect_ok(
        runtime.tool_definitions(&instance),
        "tools after failed reload",
    );
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].name.as_str(), "reload_echo");
    let pending = expect_ok(
        runtime.pending_interactions(&instance),
        "pending after failed reload",
    );
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].request_id(), request_id);
    assert_eq!(
        expect_ok(runtime.job(&job_id), "job after failed reload").job_id(),
        job_id
    );
    assert!(!expect_ok(
        runtime.effective_plugin_capabilities(&instance, APP_ID),
        "effective grants after failed reload"
    )
    .is_empty());
    expect_ok(
        runtime.unregister_local_ui_asset(&instance, APP_ID, "logo"),
        "old asset registration stays live",
    );
    let re_registered = expect_ok(
        runtime.register_local_ui_asset(&instance, APP_ID, "logo", pixels),
        "reregister asset after unregister",
    );
    assert_ne!(old_asset, re_registered);

    let pending = expect_ok(runtime.pending_interactions(&instance), "pending");
    let token = match pending.first() {
        Some(view) => view.token(),
        None => panic!("the surviving interaction is no longer pending"),
    };
    let _resolved = expect_ok(
        runtime.resolve_interaction(
            &instance,
            freya_runtime::InteractionResponse::new(
                token,
                ApprovalDecision::Approve,
                HostValue::Null,
            ),
        ),
        "resolve surviving interaction",
    );
    expect_ok(
        block_on(interaction.wait()),
        "interaction wait after resolution",
    );
    assert!(
        expect_ok(runtime.cancel_job(&job_id), "cancel surviving job"),
        "surviving job is still cancellable"
    );
    let cancelled = expect_err(block_on(job.wait()));
    assert_eq!(cancelled.code(), RuntimeErrorCode::JobCancelled);

    let _stop = expect_ok(
        block_on(runtime.stop_app(&instance)),
        "stop after failed reload",
    );
}

#[test]
fn reload_from_root_revalidates_manifest_files_symlinks_and_modules() {
    let directory = TempDirectory::new("root-reload");
    // Place the package under a real package root for discovery.
    let root = directory.path().join("packages");
    let package_root = root.join("app-package");
    write_file_package(&package_root, "1.0.0", "one", "one");
    let catalog = expect_ok(
        discover_packages(std::slice::from_ref(&root)),
        "discover initial file package",
    );
    let start_package = match catalog.get(&common_expect_ok(PackageId::new("lua.reload.file.app")))
    {
        Some(package) => package.lua_package().clone(),
        None => panic!("the initial package was not discovered"),
    };
    let runtime = Runtime::without_provider();
    let instance = expect_ok(
        block_on(runtime.start_app(start_package, Vec::new())),
        "start file package app",
    );
    let initial = snapshot(&runtime, &instance);
    assert_eq!(
        view_texts(initial.views()[0].tree()),
        vec!["file version one", "button:Go"]
    );
    let old_token = first_action(initial.views()[0].tree());
    let probe = expect_ok(
        block_on(runtime.run(&instance, "probe", HostValue::Null)),
        "run probe",
    );
    assert_eq!(
        probe.value().get("module"),
        Some(&HostValue::String("one".to_owned()))
    );
    assert_eq!(
        probe.value().get("version"),
        Some(&HostValue::String("1.0.0".to_owned()))
    );

    write_file_package(&package_root, "2.0.0", "two", "two");
    let outcome = expect_ok(
        block_on(runtime.reload_package_from_root(&instance, &package_root)),
        "reload changed package root",
    );
    assert_eq!(outcome.previous_version().as_str(), "1.0.0");
    assert_eq!(outcome.version().as_str(), "2.0.0");
    let after = snapshot(&runtime, &instance);
    assert!(after.revision() > initial.revision());
    assert_eq!(
        view_texts(after.views()[0].tree()),
        vec!["file version two", "button:Go"]
    );
    expect_code(
        dispatch(&runtime, old_token, HostValue::Null),
        RuntimeErrorCode::UiActionRejected,
        "old file package token",
    );
    let probe = expect_ok(
        block_on(runtime.run(&instance, "probe", HostValue::Null)),
        "run probe",
    );
    assert_eq!(
        probe.value().get("module"),
        Some(&HostValue::String("two".to_owned()))
    );
    assert_eq!(
        probe.value().get("version"),
        Some(&HostValue::String("2.0.0".to_owned()))
    );
    let manifest = fs::read_to_string(package_root.join("app.toml"))
        .unwrap_or_else(|error| panic!("read manifest: {error}"));

    // A malformed manifest fails strict parsing before the runtime is touched.
    write_file(package_root.join("app.toml"), "schema =\nunknown = [\n");
    expect_code(
        block_on(runtime.reload_package_from_root(&instance, &package_root)),
        RuntimeErrorCode::ManifestInvalid,
        "malformed manifest",
    );
    write_file(package_root.join("app.toml"), &manifest);

    // An unknown module required by the entry fails at load and keeps the old
    // generation serving.
    write_file(
        package_root.join("host/init.lua"),
        "local missing = require(\"missing.module\")\nreturn missing\n",
    );
    expect_code(
        block_on(runtime.reload_package_from_root(&instance, &package_root)),
        RuntimeErrorCode::LuaFailed,
        "unknown module load failure",
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&instance, "probe", HostValue::Null)),
            "run probe"
        )
        .value()
        .get("module"),
        Some(&HostValue::String("two".to_owned()))
    );
    write_file(
        package_root.join("host/init.lua"),
        &file_app_source("2.0.0", "two", "two"),
    );

    // Invalid Lua syntax in a module fails closed and keeps the new generation.
    fs::write(
        package_root.join("lib/value.lua"),
        "return { value = function( end",
    )
    .unwrap_or_else(|error| panic!("write invalid module: {error}"));
    expect_code(
        block_on(runtime.reload_package_from_root(&instance, &package_root)),
        RuntimeErrorCode::PackageLayoutInvalid,
        "invalid module syntax",
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&instance, "probe", HostValue::Null)),
            "run probe"
        )
        .value()
        .get("module"),
        Some(&HostValue::String("two".to_owned()))
    );

    // A symlink inside the package tree fails closed.
    fs::write(
        directory.path().join("outside.lua"),
        "return { value = 'outside' }",
    )
    .unwrap_or_else(|error| panic!("write outside module: {error}"));
    let _ = fs::remove_file(package_root.join("lib/value.lua"));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            directory.path().join("outside.lua"),
            package_root.join("lib/value.lua"),
        )
        .unwrap_or_else(|error| panic!("create symlink: {error}"));
        let symlink_error = expect_err(block_on(
            runtime.reload_package_from_root(&instance, &package_root),
        ));
        assert_eq!(symlink_error.code(), RuntimeErrorCode::PackageLayoutInvalid);
    }
    let _ = fs::remove_file(package_root.join("lib/value.lua"));
    write_file(
        package_root.join("lib/value.lua"),
        "return { value = 'two' }",
    );

    // Hidden entries and trees beyond the shared installation bounds fail
    // closed on the reload path before any runtime state changes.
    write_file(package_root.join(".secret"), "return {}\n");
    let hidden_error = expect_err(block_on(
        runtime.reload_package_from_root(&instance, &package_root),
    ));
    assert_eq!(
        hidden_error.code(),
        RuntimeErrorCode::PackageLayoutInvalid,
        "{hidden_error}"
    );
    assert!(hidden_error.message().contains("hidden"), "{hidden_error}");
    let _ = fs::remove_file(package_root.join(".secret"));
    let deep_root = package_root.join("host").join("d00");
    let mut nested = deep_root.clone();
    expect_ok(fs::create_dir_all(&nested), "create reload depth directory");
    for index in 1..PackageInstallLimits::DEFAULT_MAX_DEPTH {
        nested = nested.join(format!("d{index:02}"));
        expect_ok(
            fs::create_dir_all(&nested),
            "create nested reload depth directory",
        );
    }
    expect_code(
        block_on(runtime.reload_package_from_root(&instance, &package_root)),
        RuntimeErrorCode::PackageLayoutInvalid,
        "oversized reload tree depth",
    );
    expect_ok(
        fs::remove_dir_all(&deep_root),
        "remove reload depth directories",
    );

    // An escaping entry path fails with the stable manifest path-escape code.
    write_file(
        package_root.join("app.toml"),
        &manifest.replace("entry = \"host/init.lua\"", "entry = \"../outside.lua\""),
    );
    expect_code(
        block_on(runtime.reload_package_from_root(&instance, &package_root)),
        RuntimeErrorCode::ManifestPathEscape,
        "escaping entry path",
    );

    // A changed manifest identity mismatches the mounted app package.
    write_file(
        package_root.join("app.toml"),
        &manifest.replace(
            "id = \"lua.reload.file.app\"",
            "id = \"lua.reload.file.other\"",
        ),
    );
    expect_code(
        block_on(runtime.reload_package_from_root(&instance, &package_root)),
        RuntimeErrorCode::ReloadRejected,
        "changed app identity",
    );

    // A manifest kind flip cannot replace the app package with a plugin.
    let mut plugin_manifest = manifest.clone();
    plugin_manifest = plugin_manifest.replace("kind = \"app\"", "kind = \"plugin\"");
    plugin_manifest = plugin_manifest.replace("ui = \"ui/v1\"\n", "");
    plugin_manifest = plugin_manifest.replace("ui_slots = [\"main\"]\n", "");
    write_file(package_root.join("app.toml"), &plugin_manifest);
    expect_code(
        block_on(runtime.reload_package_from_root(&instance, &package_root)),
        RuntimeErrorCode::ReloadRejected,
        "app kind changed to plugin",
    );

    // A skill package cannot be reloaded as app or private plugin.
    let skill_root = root.join("skill-package");
    write_file(
        skill_root.join("app.toml"),
        r#"schema = "manifest/v1"
id = "lua.reload.file.skill"
kind = "skill"
version = "0.1.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
"#,
    );
    write_file(
        skill_root.join("host/init.lua"),
        "return { skill = true }\n",
    );
    expect_code(
        block_on(runtime.reload_package_from_root(&instance, &skill_root)),
        RuntimeErrorCode::PackageNotLaunchable,
        "skill package reload",
    );

    // A new missing required dependency is rejected before the kernel loads it.
    write_file(
        package_root.join("app.toml"),
        &manifest.replace(
            "entry = \"host/init.lua\"",
            "inject = [\"missing.service\"]\nentry = \"host/init.lua\"",
        ),
    );
    expect_code(
        block_on(runtime.reload_package_from_root(&instance, &package_root)),
        RuntimeErrorCode::ReloadRejected,
        "missing required dependency",
    );

    // A valid version three reloads from a discovered package through a fresh
    // realm and module cache.
    write_file(
        package_root.join("app.toml"),
        &manifest.replace("version = \"2.0.0\"", "version = \"3.0.0\""),
    );
    write_file(
        package_root.join("lib/value.lua"),
        "return { value = 'three' }",
    );
    write_file(
        package_root.join("host/init.lua"),
        &file_app_source("3.0.0", "three", "three"),
    );
    let catalog = expect_ok(
        discover_packages(std::slice::from_ref(&root)),
        "re-discover changed package",
    );
    let discovered_package =
        match catalog.get(&expect_ok(PackageId::new("lua.reload.file.app"), "id")) {
            Some(package) => package.clone(),
            None => panic!("the changed package was not discovered"),
        };
    assert_eq!(discovered_package.kind(), PackageKind::App);
    let outcome = expect_ok(
        block_on(runtime.reload_discovered_package(&instance, discovered_package)),
        "reload discovered package",
    );
    assert_eq!(outcome.version().as_str(), "3.0.0");
    let probe = expect_ok(
        block_on(runtime.run(&instance, "probe", HostValue::Null)),
        "run probe",
    );
    assert_eq!(
        probe.value().get("module"),
        Some(&HostValue::String("three".to_owned()))
    );
    assert_eq!(
        probe.value().get("version"),
        Some(&HostValue::String("3.0.0".to_owned()))
    );
    let _stop = expect_ok(
        block_on(runtime.stop_app(&instance)),
        "stop file package app",
    );
}

#[test]
fn reload_rejects_identity_trust_kind_and_dependency_contract_changes() {
    let runtime = Runtime::without_provider();
    let app_source = r#"
freya.context.register_service("app.service", function()
    return { app = true }
end)
freya.app.command("probe", function()
    return { version = "one" }
end)
"#;
    let app_v1 = LuaPackage::new("lua.reload.dep.app", "1.0.0")
        .provide("app.service")
        .require("plugin.service")
        .with_source(PackageSource::inline(
            app_source,
            "@lua.reload.dep.app/init.lua",
        ));
    let plugin_a_source = r#"
freya.context.register_service("plugin.service", function()
    return { plugin = "one" }
end)
"#;
    let plugin_a_v1 = LuaPackage::new("lua.reload.dep.plugin-a", "1.0.0")
        .provide("plugin.service")
        .with_source(PackageSource::inline(
            plugin_a_source,
            "@lua.reload.dep.plugin-a/init.lua",
        ));
    let plugin_b_v1 = LuaPackage::new("lua.reload.dep.plugin-b", "1.0.0")
        .require("app.service")
        .with_source(PackageSource::inline(
            "freya.app.command('noop', function() return true end)",
            "@lua.reload.dep.plugin-b/init.lua",
        ));
    let instance = expect_ok(
        block_on(runtime.start_app(app_v1, vec![plugin_a_v1, plugin_b_v1])),
        "start dependency app",
    );
    let before = snapshot(&runtime, &instance);
    let before_revision = before.revision();

    let missing_required = LuaPackage::new("lua.reload.dep.app", "2.0.0")
        .provide("app.service")
        .require("missing.service")
        .with_source(PackageSource::inline(
            app_source,
            "@lua.reload.dep.app/v2/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_app(&instance, missing_required)),
        RuntimeErrorCode::ReloadRejected,
        "app reload with a missing required provider",
    );
    let dropped_provide = LuaPackage::new("lua.reload.dep.app", "2.0.0")
        .require("plugin.service")
        .with_source(PackageSource::inline(
            app_source,
            "@lua.reload.dep.app/v2/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_app(&instance, dropped_provide)),
        RuntimeErrorCode::ReloadRejected,
        "app reload dropping a service required by a plugin",
    );
    let wrong_app_id =
        LuaPackage::new("lua.reload.other.app", "2.0.0").with_source(PackageSource::inline(
            "freya.app.command('probe', function() return true end)",
            "@other/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_app(&instance, wrong_app_id)),
        RuntimeErrorCode::ReloadRejected,
        "app reload with a different package identity",
    );
    let trusted_app = LuaPackage::new("lua.reload.dep.app", "2.0.0")
        .provide("app.service")
        .require("plugin.service")
        .with_trust_mode(RealmTrustMode::HostTrusted)
        .with_source(PackageSource::inline(
            app_source,
            "@lua.reload.dep.app/v2/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_app(&instance, trusted_app)),
        RuntimeErrorCode::InvalidArgument,
        "app reload with a non-AppManaged trust mode",
    );

    let plugin_a_missing_provide = LuaPackage::new("lua.reload.dep.plugin-a", "2.0.0").with_source(
        PackageSource::inline(plugin_a_source, "@lua.reload.dep.plugin-a/v2/init.lua"),
    );
    expect_code(
        block_on(runtime.reload_plugin(&instance, plugin_a_missing_provide)),
        RuntimeErrorCode::ReloadRejected,
        "plugin reload dropping a required service",
    );
    let plugin_a_duplicate_provide = LuaPackage::new("lua.reload.dep.plugin-a", "2.0.0")
        .provide("plugin.service")
        .provide("app.service")
        .with_source(PackageSource::inline(
            plugin_a_source,
            "@lua.reload.dep.plugin-a/v2/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_plugin(&instance, plugin_a_duplicate_provide)),
        RuntimeErrorCode::ReloadRejected,
        "plugin reload adding a duplicate provider",
    );
    let plugin_a_cycle = LuaPackage::new("lua.reload.dep.plugin-a", "2.0.0")
        .provide("plugin.service")
        .require("app.service")
        .with_source(PackageSource::inline(
            plugin_a_source,
            "@lua.reload.dep.plugin-a/v2/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_plugin(&instance, plugin_a_cycle)),
        RuntimeErrorCode::ReloadRejected,
        "plugin reload creating a dependency cycle",
    );
    let trusted_plugin = LuaPackage::new("lua.reload.dep.plugin-a", "2.0.0")
        .provide("plugin.service")
        .with_trust_mode(RealmTrustMode::HostTrusted)
        .with_source(PackageSource::inline(
            plugin_a_source,
            "@lua.reload.dep.plugin-a/v2/init.lua",
        ));
    expect_code(
        block_on(runtime.reload_plugin(&instance, trusted_plugin)),
        RuntimeErrorCode::InvalidArgument,
        "plugin reload with a non-AppManaged trust mode",
    );
    expect_code(
        block_on(runtime.reload_plugin(
            &instance,
            LuaPackage::new("lua.reload.dep.app", "2.0.0").with_source(PackageSource::inline(
                app_source,
                "@lua.reload.dep.app/v2/init.lua",
            )),
        )),
        RuntimeErrorCode::ReloadRejected,
        "reload the app package through reload_plugin",
    );

    let after = snapshot(&runtime, &instance);
    assert_eq!(after.revision(), before_revision);
    assert_eq!(
        expect_ok(
            block_on(runtime.call_service(&instance, "app.service", HostValue::Null)),
            "app service unchanged",
        )
        .get("app"),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.call_service(&instance, "plugin.service", HostValue::Null)),
            "plugin service unchanged",
        )
        .get("plugin"),
        Some(&HostValue::String("one".to_owned()))
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&instance, "probe", HostValue::Null)),
            "probe unchanged"
        )
        .value()
        .get("version"),
        Some(&HostValue::String("one".to_owned()))
    );

    let _stop = expect_ok(block_on(runtime.stop_app(&instance)), "stop dependency app");
    expect_code(
        block_on(runtime.reload_app(&instance, app("2.0.0", APP_V2))),
        RuntimeErrorCode::InstanceNotFound,
        "reload after stop",
    );
}

#[test]
fn committed_reload_facts_are_ordered_durable_and_skip_failed_reloads() {
    let directory = TempDirectory::new("durable");
    let runtime = Runtime::without_provider_with_event_log(Arc::new(expect_ok(
        EventLogService::open_file(directory.path(), EventLogLimits::default()),
        "open durable log",
    )));
    let instance = expect_ok(
        block_on(runtime.start_app(app("1.0.0", APP_V1), Vec::new())),
        "start durable app",
    );
    let stream = expect_ok(RuntimeHandle::package_event_stream(), "package stream id");
    assert!(expect_ok(
        runtime.read_events(&instance, &stream, None, 16),
        "initial facts"
    )
    .is_empty());

    let first = expect_ok(
        block_on(runtime.reload_app(&instance, app("2.0.0", APP_V2))),
        "first reload",
    );
    let broken = LuaPackage::new(APP_ID, "3.0.0").with_source(PackageSource::inline(
        "error('invalid candidate')",
        "@lua.reload.app/broken/init.lua",
    ));
    expect_code(
        block_on(runtime.reload_app(&instance, broken)),
        RuntimeErrorCode::LuaFailed,
        "failed reload must not record a fact",
    );
    let second = expect_ok(
        block_on(runtime.reload_app(&instance, app("3.0.0", APP_V2))),
        "second reload",
    );

    let entries = expect_ok(
        runtime.read_events(&instance, &stream, None, 16),
        "reload facts",
    );
    assert_eq!(entries.len(), 2);
    let transitions: Vec<(String, String, HostValue)> = entries
        .iter()
        .map(|entry| match entry.kind() {
            EventLogKind::WorkflowTransition(transition) => (
                transition.from().to_owned(),
                transition.to().to_owned(),
                transition.payload().clone(),
            ),
            other => panic!("expected workflow_transition reload fact, got {other:?}"),
        })
        .collect();
    assert_eq!(transitions[0].0, "1.0.0");
    assert_eq!(transitions[0].1, "2.0.0");
    assert_eq!(transitions[1].0, "2.0.0");
    assert_eq!(transitions[1].1, "3.0.0");
    assert_eq!(
        transitions[0].2.get("plugin"),
        Some(&HostValue::String(APP_ID.to_owned()))
    );
    assert_eq!(
        transitions[0].2.get("role"),
        Some(&HostValue::String("app".to_owned()))
    );
    assert_ne!(
        transitions[0].2.get("previous_generation"),
        transitions[0].2.get("generation")
    );
    assert!(first.generation() != second.generation());
    let sequences: Vec<u64> = entries.iter().map(|entry| entry.sequence().get()).collect();
    assert_eq!(sequences, vec![1, 2]);

    expect_ok(block_on(runtime.stop_app(&instance)), "stop durable app");
    drop(runtime);

    let reopened = Runtime::without_provider_with_event_log(Arc::new(expect_ok(
        EventLogService::open_file(directory.path(), EventLogLimits::default()),
        "reopen durable log",
    )));
    let recovered = expect_ok(
        reopened.read_events(&instance, &stream, None, 16),
        "read recovered reload facts",
    );
    assert_eq!(recovered.len(), 2);
    assert_eq!(recovered[1].sequence().get(), 2);
    expect_code(
        block_on(reopened.reload_app(&instance, app("4.0.0", APP_V2))),
        RuntimeErrorCode::InstanceNotFound,
        "recovered facts grant no reload authority",
    );
}

#[test]
fn reloading_one_instance_leaves_a_sibling_instance_untouched() {
    let runtime = Runtime::without_provider();
    let first = expect_ok(
        block_on(runtime.start_app(app("1.0.0", APP_V1), Vec::new())),
        "first app",
    );
    let second = expect_ok(
        block_on(runtime.start_app(app("1.0.0", APP_V1), Vec::new())),
        "second app",
    );
    let second_before = snapshot(&runtime, &second);
    let second_token = first_action(second_before.views()[0].tree());
    let second_revision = second_before.revision();

    let _outcome = expect_ok(
        block_on(runtime.reload_app(&first, app("2.0.0", APP_V2))),
        "reload first instance",
    );
    assert_eq!(
        view_texts(snapshot(&runtime, &first).views()[0].tree()),
        vec!["version two", "button:Bump"]
    );
    let second_after = snapshot(&runtime, &second);
    assert_eq!(second_after.revision(), second_revision);
    assert_eq!(
        view_texts(second_after.views()[0].tree()),
        vec!["version one", "button:Bump"]
    );
    expect_ok(
        dispatch(&runtime, second_token, HostValue::Null),
        "sibling token still valid",
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&second, "probe", HostValue::Null)),
            "sibling probe"
        )
        .value()
        .get("version"),
        Some(&HostValue::String("one".to_owned()))
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&first, "probe", HostValue::Null)),
            "reloaded probe"
        )
        .value()
        .get("version"),
        Some(&HostValue::String("two".to_owned()))
    );

    let report = expect_ok(block_on(runtime.stop_app(&first)), "stop reloaded first");
    assert!(report.scope_closed());
    assert!(report.remaining_tools() == 0);
    expect_code(
        block_on(runtime.run(&first, "probe", HostValue::Null)),
        RuntimeErrorCode::InstanceNotFound,
        "run after reload stop",
    );
    let _stop = expect_ok(block_on(runtime.stop_app(&second)), "stop sibling");
}

const GATED_APP_ID: &str = "lua.reload.gated";

const GATED_V1: &str = r#"
local hold = false
freya.app.command("arm", function()
    hold = true
    freya.ui.invalidate("gated.main")
    return { armed = true }
end)
freya.ui.view("gated.main", { slot = "main", title = "Gated" }, function()
    if hold then
        local reply = freya.llm.generate({ prompt = "hold", model = "scripted/model" })
        return { type = "text", key = "label", text = "late " .. reply.text }
    end
    return { type = "text", key = "label", text = "idle" }
end)
"#;

const GATED_V2: &str = r#"
freya.ui.view("gated.main", { slot = "main", title = "Gated" }, function()
    return { type = "text", key = "label", text = "fresh two" }
end)
"#;

#[test]
fn reloading_cancels_a_gated_active_run_without_waiting_for_its_model_gate() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = expect_ok(
        ScriptedGenerator::with_text("scripted/model", "held"),
        "generator",
    )
    .with_gate(gate.clone())
    .with_entry_signal(entered_tx);
    let runtime = Runtime::new(Provider::new(Arc::new(generator)));
    let app_id = "lua.reload.longrun.app";
    let v1 = LuaPackage::new(app_id, "1.0.0").with_source(PackageSource::inline(
        r#"
        freya.app.command("long", function()
            local reply = freya.llm.generate({ prompt = "hold", model = "scripted/model" })
            return { reply = reply.text }
        end)
        freya.app.command("probe", function()
            return { version = "one" }
        end)
        "#,
        "@lua.reload.longrun.app/one/init.lua",
    ));
    let v2 = LuaPackage::new(app_id, "2.0.0").with_source(PackageSource::inline(
        r#"
        freya.app.command("probe", function()
            return { version = "two" }
        end)
        "#,
        "@lua.reload.longrun.app/two/init.lua",
    ));
    let instance = expect_ok(
        block_on(runtime.start_app(v1, Vec::new())),
        "start long run app",
    );
    let run = expect_ok(
        runtime.start_run(&instance, "long", HostValue::Null),
        "start long run",
    );
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the long run never reached the model call: {error}"),
    }
    let (run_tx, run_rx) = channel();
    let run_thread = std::thread::spawn(move || {
        let result = block_on(run.wait());
        let _sent = run_tx.send(result.map(|_| ()).map_err(|error| error.code()));
    });
    let outcome = expect_ok(
        block_on(runtime.reload_app(&instance, v2)),
        "reload while a run waits on a gated model call",
    );
    assert_eq!(outcome.version().as_str(), "2.0.0");
    match run_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Err(RuntimeErrorCode::RunCancelled)) => {}
        Ok(Ok(())) => panic!("the cancelled run unexpectedly succeeded"),
        Ok(Err(code)) => panic!("the cancelled run reported {code}"),
        Err(error) => panic!("the cancelled run waiter did not resolve: {error}"),
    }
    gate.open();
    if let Err(error) = run_thread.join() {
        panic!("the run waiter thread panicked: {error:?}");
    }
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&instance, "probe", HostValue::Null)),
            "reloaded probe"
        )
        .value()
        .get("version"),
        Some(&HostValue::String("two".to_owned()))
    );
    let cancelled = expect_err(block_on(runtime.run(&instance, "long", HostValue::Null)));
    assert_eq!(cancelled.code(), RuntimeErrorCode::LuaFailed);
    let _stop = expect_ok(block_on(runtime.stop_app(&instance)), "stop long run app");
}

#[test]
fn reloading_during_a_gated_render_discards_the_late_result_and_rejects_a_concurrent_reload() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = expect_ok(
        ScriptedGenerator::with_text("scripted/model", "held"),
        "generator",
    )
    .with_gate(gate.clone())
    .with_entry_signal(entered_tx);
    let runtime = Runtime::new(Provider::new(Arc::new(generator)));
    let gated_v1 = LuaPackage::new(GATED_APP_ID, "1.0.0").with_source(PackageSource::inline(
        GATED_V1,
        "@lua.reload.gated/one/init.lua",
    ));
    let gated_v2 = LuaPackage::new(GATED_APP_ID, "2.0.0").with_source(PackageSource::inline(
        GATED_V2,
        "@lua.reload.gated/two/init.lua",
    ));
    let gated_v1_for_third = gated_v1.clone();
    let instance = expect_ok(
        block_on(runtime.start_app(gated_v1, Vec::new())),
        "start gated app",
    );
    let before = snapshot(&runtime, &instance);
    assert_eq!(view_texts(before.views()[0].tree()), vec!["idle"]);
    let old_generation = match runtime.app_runtime(&instance) {
        Some(runtime) => runtime.generation(),
        None => panic!("the gated app has no active runtime"),
    };
    let _arm = expect_ok(
        runtime.start_run(&instance, "arm", HostValue::Null),
        "arm run",
    );
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the gated view never reached the model call: {error}"),
    }

    let thread_runtime = runtime.handle();
    let thread_instance = instance.clone();
    let candidate = gated_v2.clone();
    let (result_tx, result_rx) = channel();
    let reload_thread = std::thread::spawn(move || {
        let result = block_on(thread_runtime.reload_app(&thread_instance, candidate));
        let _sent = result_tx.send(result);
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut committed = false;
    while std::time::Instant::now() < deadline {
        let generation = runtime
            .app_runtime(&instance)
            .map(|runtime| runtime.generation());
        if generation.is_some_and(|generation| generation != old_generation) {
            committed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        committed,
        "the reload did not publish the new generation while the old render was gated"
    );
    expect_code(
        block_on(runtime.reload_app(&instance, gated_v2.clone())),
        RuntimeErrorCode::ReloadPending,
        "concurrent reload while the first is draining",
    );
    gate.open();
    let outcome = match result_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => panic!("the gated reload failed: {error}"),
        Err(error) => panic!("the gated reload did not finish: {error}"),
    };
    if let Err(error) = reload_thread.join() {
        panic!("the reload thread panicked: {error:?}");
    }
    assert_eq!(outcome.version().as_str(), "2.0.0");
    assert_ne!(outcome.previous_generation(), outcome.generation());
    let after = snapshot(&runtime, &instance);
    assert_eq!(
        view_texts(after.views()[0].tree()),
        vec!["fresh two"],
        "the late old-generation render must be discarded"
    );
    assert_eq!(
        after.revision(),
        before.revision() + 1,
        "only the committed replacement render publishes a revision"
    );
    let third = expect_ok(
        block_on(runtime.reload_app(&instance, gated_v1_for_third)),
        "a sequential reload after the rejected concurrent one",
    );
    assert_eq!(third.version().as_str(), "1.0.0");
    assert_eq!(
        view_texts(snapshot(&runtime, &instance).views()[0].tree()),
        vec!["idle"]
    );
    let _stop = expect_ok(block_on(runtime.stop_app(&instance)), "stop gated app");
}

#[test]
fn reload_after_package_store_upgrade_reloads_the_installed_version() {
    let directory = TempDirectory::new("store");
    let store_root = directory.path().join("store");
    write_file(store_root.join(".keep"), "");
    let _ = fs::remove_file(store_root.join(".keep"));
    let store = expect_ok(PackageStore::open(&store_root), "open package store");
    let source_v1 = directory.path().join("source-v1");
    write_file_package(&source_v1, "1.0.0", "one", "one");
    let installed_v1 = expect_ok(store.install_directory(&source_v1), "install v1");
    assert_eq!(installed_v1.version().as_str(), "1.0.0");
    let catalog = expect_ok(
        discover_packages(&[store.root().to_path_buf()]),
        "discover store",
    );
    let start_package = match catalog.get(&expect_ok(PackageId::new("lua.reload.file.app"), "id")) {
        Some(package) => package.lua_package().clone(),
        None => panic!("installed package not discovered"),
    };
    let runtime = Runtime::without_provider();
    let instance = expect_ok(
        block_on(runtime.start_app(start_package, Vec::new())),
        "start store app",
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&instance, "probe", HostValue::Null)),
            "probe one"
        )
        .value()
        .get("version"),
        Some(&HostValue::String("1.0.0".to_owned()))
    );

    let source_v2 = directory.path().join("source-v2");
    write_file_package(&source_v2, "2.0.0", "two", "two");
    let installed_v2 = expect_ok(
        store.install_directory_with_policy(&source_v2, PackageReplacePolicy::AllowNewerVersion),
        "install v2",
    );
    assert_eq!(installed_v2.version().as_str(), "2.0.0");
    let lookup = expect_ok(
        store.lookup(&expect_ok(PackageId::new("lua.reload.file.app"), "id")),
        "lookup v2",
    );
    assert_eq!(
        lookup.map(|package| package.version().as_str().to_owned()),
        Some("2.0.0".to_owned())
    );
    let outcome = expect_ok(
        block_on(runtime.reload_package_from_root(&instance, installed_v2.package_root())),
        "reload installed v2",
    );
    assert_eq!(outcome.previous_version().as_str(), "1.0.0");
    assert_eq!(outcome.version().as_str(), "2.0.0");
    let probe = expect_ok(
        block_on(runtime.run(&instance, "probe", HostValue::Null)),
        "probe two",
    );
    assert_eq!(
        probe.value().get("version"),
        Some(&HostValue::String("2.0.0".to_owned()))
    );
    assert_eq!(
        probe.value().get("module"),
        Some(&HostValue::String("two".to_owned()))
    );
    let rediscovered = expect_ok(
        discover_packages(&[store.root().to_path_buf()]),
        "rediscover store",
    );
    let installed_package =
        match rediscovered.get(&expect_ok(PackageId::new("lua.reload.file.app"), "id")) {
            Some(package) => package,
            None => panic!("upgraded package not discovered"),
        };
    assert_eq!(
        installed_package.manifest().package_version().as_str(),
        "2.0.0"
    );
    let _stop = expect_ok(block_on(runtime.stop_app(&instance)), "stop store app");
}

fn file_app_source(version: &str, content: &str, module: &str) -> String {
    format!(
        r#"
local value = require("lib.value")
assert(value.value == "{module}", "module cache must be fresh")
freya.app.command("probe", function()
    return {{ version = "{version}", module = value.value }}
end)
freya.ui.view("app.main", {{ slot = "main", title = "App" }}, function()
    return {{
        type = "column",
        key = "root",
        children = {{
            {{ type = "text", key = "label", text = "file version {content}" }},
            {{ type = "button", key = "go", label = "Go", action = "go" }}
        }}
    }}
end)
freya.ui.action("app.main", "go", function()
    return {{ go = "{version}" }}
end)
"#
    )
}

fn write_file_package(root: &Path, version: &str, content: &str, module: &str) {
    write_file(
        root.join("app.toml"),
        &format!(
            r#"schema = "manifest/v1"
id = "lua.reload.file.app"
kind = "app"
version = "{version}"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
ui = "ui/v1"
ui_slots = ["main"]
"#
        ),
    );
    write_file(
        root.join("lib/value.lua"),
        &format!("return {{ value = \"{module}\" }}\n"),
    );
    write_file(
        root.join("host/init.lua"),
        &file_app_source(version, content, module),
    );
}

fn write_file(path: PathBuf, content: &str) {
    if let Some(parent) = path.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            panic!("create `{}`: {error}", parent.display());
        }
    }
    if let Err(error) = fs::write(&path, content) {
        panic!("write `{}`: {error}", path.display());
    }
}

struct TempDirectory {
    path: PathBuf,
}

impl TempDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let counter = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-reload-{label}-{}-{counter}",
            std::process::id()
        ));
        if let Err(error) = fs::create_dir_all(&path) {
            panic!("create temp directory `{}`: {error}", path.display());
        }
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn a_failed_staged_reload_keeps_old_generation_jobs_and_interactions_serving() {
    let runtime = Runtime::without_provider();
    let instance = expect_ok(
        block_on(runtime.start_app(app("1.0.0", APP_V1), Vec::new())),
        "start app",
    );
    let context = app_context(&runtime, &instance, APP_ID);
    let interaction = expect_ok(
        runtime.request_interaction(&context, approval_prompt("survives registration rollback")),
        "pending interaction before failed reload",
    );
    let request_id = interaction.request_id();
    let gate_event = JobSpec::new("gated", HostValue::Null);
    let gate_spec = expect_ok(gate_event, "gated job spec");
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
    let gated_job = expect_ok(
        runtime.submit_job(&instance, APP_ID, gate_spec, move |_context, _input| {
            Box::pin(async move {
                match gate_rx.await {
                    Ok(result) => result,
                    Err(_) => match JobFailure::new("GATE_DROPPED", "the gate was dropped") {
                        Ok(failure) => Err(failure),
                        Err(error) => panic!("the test failure envelope must be valid: {error}"),
                    },
                }
            })
        }),
        "submit gated job before failed reload",
    );
    let gated_id = gated_job.job_id();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match runtime.job(&gated_id) {
            Ok(record) if record.state() == JobState::Running => break,
            Ok(_) => {}
            Err(error) => panic!("the gated job lookup failed: {error}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the gated job never entered Running"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    // The replacement loads its Lua entry (after the activation added its job
    // and interaction revocation effects) but fails registration because it
    // provides an undeclared service.
    let partial = LuaPackage::new(APP_ID, "2.0.0").with_source(PackageSource::inline(
        r#"freya.context.register_service("reload.service", function()
    return { version = "two" }
end)"#,
        "@lua.reload.app/partial-provide/init.lua",
    ));
    let error = expect_err(block_on(runtime.reload_app(&instance, partial)));
    assert_eq!(error.code(), RuntimeErrorCode::ReloadRejected, "{error}");

    assert_eq!(
        expect_ok(runtime.job(&gated_id), "gated job after failed reload").state(),
        JobState::Running,
        "a failed staged rollback must not cancel the serving generation's running job"
    );
    let pending = expect_ok(
        runtime.pending_interactions(&instance),
        "pending interaction after failed reload",
    );
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].request_id(), request_id);

    let _completed = gate_tx.send(Ok(HostValue::String("finished".to_owned())));
    let record = expect_ok(
        block_on(runtime.wait_job(&gated_id)),
        "wait running job after failed reload",
    );
    assert_eq!(record.state(), JobState::Succeeded);
    assert_eq!(
        record.result(),
        Some(&HostValue::String("finished".to_owned()))
    );

    let ready_spec = expect_ok(JobSpec::new("after", HostValue::Null), "ready spec");
    let ready = expect_ok(
        runtime.submit_job(&instance, APP_ID, ready_spec, |_context, _input| {
            Box::pin(async { Ok(HostValue::Bool(true)) })
        }),
        "submit new job after failed reload",
    );
    let ready_record = expect_ok(
        block_on(runtime.wait_job(&ready.job_id())),
        "wait new job after failed reload",
    );
    assert_eq!(ready_record.state(), JobState::Succeeded);

    let cancel_spec = expect_ok(JobSpec::new("cancel", HostValue::Null), "cancel spec");
    let cancellable = expect_ok(
        runtime.submit_job(&instance, APP_ID, cancel_spec, |_context, _input| {
            Box::pin(std::future::pending::<Result<HostValue, JobFailure>>())
        }),
        "submit cancellable job after failed reload",
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match runtime.job(&cancellable.job_id()) {
            Ok(record) if record.state() == JobState::Running => break,
            Ok(_) => {}
            Err(error) => panic!("the cancellable job lookup failed: {error}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the cancellable job never entered Running"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(expect_ok(
        runtime.cancel_job(&cancellable.job_id()),
        "cancel job after failed reload"
    ));
    let cancelled = expect_err(block_on(runtime.wait_job(&cancellable.job_id())));
    assert_eq!(cancelled.code(), RuntimeErrorCode::JobCancelled);
    let summaries = expect_ok(
        runtime.list_jobs(&instance),
        "list jobs after failed reload",
    );
    assert!(summaries
        .iter()
        .any(|summary| summary.job_id() == ready.job_id()));
    assert!(summaries.iter().any(|summary| summary.job_id() == gated_id));

    let token = match pending.first() {
        Some(view) => view.token(),
        None => panic!("the surviving interaction is no longer pending"),
    };
    let _resolved = expect_ok(
        runtime.resolve_interaction(
            &instance,
            freya_runtime::InteractionResponse::new(
                token,
                ApprovalDecision::Approve,
                HostValue::Null,
            ),
        ),
        "resolve interaction after failed reload",
    );
    assert_eq!(
        expect_ok(
            block_on(interaction.wait()),
            "wait attention after failed reload"
        )
        .decision(),
        ApprovalDecision::Approve
    );
    let fresh = expect_ok(
        runtime.request_interaction(&context, approval_prompt("fresh G1 approval")),
        "open new G1 interaction after failed reload",
    );
    let fresh_pending = expect_ok(
        runtime.pending_interactions(&instance),
        "pending fresh interaction",
    );
    let fresh_token = match fresh_pending.first() {
        Some(view) => view.token(),
        None => panic!("the fresh interaction is not pending"),
    };
    let _resolved = expect_ok(
        runtime.resolve_interaction(
            &instance,
            freya_runtime::InteractionResponse::new(
                fresh_token,
                ApprovalDecision::Deny,
                HostValue::Null,
            ),
        ),
        "resolve fresh interaction",
    );
    assert_eq!(
        expect_ok(block_on(fresh.wait()), "wait fresh interaction").decision(),
        ApprovalDecision::Deny
    );

    let _stop = expect_ok(
        block_on(runtime.stop_app(&instance)),
        "stop after failed reload",
    );
}

#[test]
fn a_failed_reload_preserves_old_generation_runs_and_queued_steer_input() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = expect_ok(
        ScriptedGenerator::with_text("scripted/model", "held"),
        "generator",
    )
    .with_gate(gate.clone())
    .with_entry_signal(entered_tx);
    let runtime = Runtime::new(Provider::new(Arc::new(generator)));
    let app_id = "lua.reload.steer.app";
    let v1 = LuaPackage::new(app_id, "1.0.0").with_source(PackageSource::inline(
        r#"
        freya.app.command("long", function()
            local reply = freya.llm.generate({ prompt = "hold", model = "scripted/model" })
            local input = freya.run.take_input()
            return { reply = reply.text, steer = input }
        end)
        freya.app.command("probe", function()
            return { version = "one" }
        end)
        freya.ui.view("steer.main", { slot = "main", title = "Steer" }, function()
            return { type = "text", key = "label", text = "old view" }
        end)
        "#,
        "@lua.reload.steer.app/one/init.lua",
    ));
    let instance = expect_ok(
        block_on(runtime.start_app(v1, Vec::new())),
        "start steer run app",
    );
    let run = expect_ok(
        runtime.start_run(&instance, "long", HostValue::Null),
        "start gated run",
    );
    let run_id = run.id().clone();
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the run never reached the model call: {error}"),
    }
    let _steered = expect_ok(
        runtime.steer_run(freya_runtime::RunSteerRequest::new(
            run_id.clone(),
            HostValue::String("keep me".to_owned()),
        )),
        "steer the gated run",
    );
    let broken = LuaPackage::new(app_id, "2.0.0").with_source(PackageSource::inline(
        "error('load exploded after the active run')\n",
        "@lua.reload.steer.app/two/init.lua",
    ));
    let failed = expect_err(block_on(runtime.reload_app(&instance, broken)));
    assert_eq!(failed.code(), RuntimeErrorCode::LuaFailed);

    assert!(
        runtime.is_run_active(&run_id),
        "a failed reload must leave the old generation's run active"
    );
    let after_failed = snapshot(&runtime, &instance);
    assert_eq!(
        view_texts(after_failed.views()[0].tree()),
        vec!["old view"],
        "a failed reload must keep the old generation's committed view"
    );
    gate.open();
    let outcome = expect_ok(
        block_on(run.wait()),
        "the preserved run must complete and observe its queued steer input",
    );
    assert_eq!(
        outcome.value().get("steer"),
        Some(&HostValue::String("keep me".to_owned())),
        "a failed reload must not clear the old run's queued steer input"
    );
    assert_eq!(
        outcome.value().get("reply"),
        Some(&HostValue::String("held".to_owned()))
    );
    assert_eq!(
        expect_ok(
            block_on(runtime.run(&instance, "probe", HostValue::Null)),
            "old probe after failed reload",
        )
        .value()
        .get("version"),
        Some(&HostValue::String("one".to_owned()))
    );
    let _stop = expect_ok(block_on(runtime.stop_app(&instance)), "stop steer run app");
}
