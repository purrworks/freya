//! Contract tests for the guarded tool dispatcher, argument schema checks and
//! Host Capability Broker tool-call grants.
//!
//! These tests drive the public runtime API. They assert that missing,
//! undeclared, denied and revoked grants, foreign or missing caller identity,
//! invalid schemas/arguments, unknown tools, stopped instances and
//! cancellation all reject before a Lua tool callback runs (proved by a Lua
//! side-effect counter), that a granted call succeeds, that revocation stops
//! further calls, and that broker-mediated source-listed Lua tools stay
//! separate from direct purr-kit bindings.

mod common;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use common::{block_on, expect_ok};
use freya_runtime::{
    AppInstanceId, CallContext, Cancellation, CapabilityDeclaration, CapabilityGrant,
    CapabilityRequest, HostValue, LuaPackage, PackageSource, Runtime, RuntimeError,
    RuntimeErrorCode, RuntimeHandle, ToolCapabilityPath,
};
use purr_kit::message::{Content, ToolArguments, ToolDefinition, ToolName};
use purr_kit::tool::{Binding, CapSet, Capability, CapabilitySlot, Registry, Tool};

fn expect_err<T, E>(result: Result<T, E>) -> E {
    match result {
        Ok(_) => panic!("expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn expect_code<T: fmt::Debug>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
    label: &str,
) {
    let error = expect_err(result);
    assert_eq!(error.code(), code, "{label}: unexpected code ({error})");
    assert!(!error.message().is_empty(), "{label}: empty message");
}

fn grant_tool_call(runtime: &RuntimeHandle, instance: &AppInstanceId, plugin: &str) {
    let _subject = expect_ok(runtime.declare_plugin_capabilities(
        instance,
        plugin,
        CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
    ));
    let _grants = expect_ok(runtime.approve_plugin_capabilities(
        instance,
        plugin,
        [CapabilityGrant::ToolCall],
    ));
}

const APP_SOURCE: &str = r#"
freya.app.command("invoke", function(input)
    local ok, result = pcall(function()
        return freya.tools.invoke(input.tool, input.arguments)
    end)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end)
"#;

const TOOL_PLUGIN_SOURCE: &str = r#"
local calls = 0
freya.context.register_service("lua.guard.count", function()
    return { calls = calls }
end)
freya.tools.register({
    name = "echo",
    description = "Echo one validated text field",
    input_schema = {
        type = "object",
        properties = {
            text = { type = "string" },
            count = { type = "integer" },
            ratio = { type = "number" },
            enabled = { type = "boolean" },
            tags = { type = "array", items = { type = "string" } },
            mode = { type = "string", enum = { "read", "write" } }
        },
        required = { "text", "mode" },
        additionalProperties = false
    }
}, function(arguments)
    calls = calls + 1
    return { echoed = arguments.text, mode = arguments.mode, calls = calls }
end)
freya.tools.register({
    name = "noop",
    description = "Accepts any object",
    input_schema = { type = "object" }
}, function(arguments)
    calls = calls + 1
    return { calls = calls }
end)
"#;

fn app_package() -> LuaPackage {
    LuaPackage::new("lua.guard.app", "1.0.0")
        .require("lua.guard.count")
        .with_source(PackageSource::inline(APP_SOURCE, "@lua.guard.app/init.lua"))
}

fn tool_package() -> LuaPackage {
    LuaPackage::new("lua.guard.tools", "1.0.0")
        .provide("lua.guard.count")
        .with_source(PackageSource::inline(
            TOOL_PLUGIN_SOURCE,
            "@lua.guard.tools/init.lua",
        ))
}

fn start(runtime: &Runtime) -> AppInstanceId {
    expect_ok(block_on(
        runtime.start_app(app_package(), vec![tool_package()]),
    ))
}

fn valid_echo_arguments() -> HostValue {
    HostValue::map([
        ("text".to_owned(), HostValue::String("hello".to_owned())),
        ("mode".to_owned(), HostValue::String("read".to_owned())),
    ])
}

fn lua_invoke(
    runtime: &RuntimeHandle,
    instance: &AppInstanceId,
    tool: &str,
    arguments: HostValue,
) -> (bool, Option<HostValue>, String) {
    let mut input = BTreeMap::new();
    let _previous = input.insert("tool".to_owned(), HostValue::String(tool.to_owned()));
    let _previous = input.insert("arguments".to_owned(), arguments);
    let outcome = expect_ok(block_on(runtime.run(
        instance,
        "invoke",
        HostValue::Map(input),
    )));
    let ok = matches!(outcome.value().get("ok"), Some(HostValue::Bool(true)));
    let error = outcome
        .value()
        .get("error")
        .and_then(HostValue::as_str)
        .unwrap_or("")
        .to_owned();
    (ok, outcome.value().get("value").cloned(), error)
}

fn call_count(runtime: &RuntimeHandle, instance: &AppInstanceId) -> i64 {
    let value = expect_ok(block_on(runtime.call_service(
        instance,
        "lua.guard.count",
        HostValue::Null,
    )));
    match value.get("calls").and_then(HostValue::as_i64) {
        Some(count) => count,
        None => panic!("the Lua side-effect counter was not returned"),
    }
}

#[test]
fn missing_and_undeclared_or_unapproved_grants_deny_before_lua_runs() {
    let runtime = Runtime::without_provider();
    let instance = start(&runtime);
    assert_eq!(call_count(&runtime, &instance), 0);

    let undeclared = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        valid_echo_arguments(),
    )));
    assert_eq!(undeclared.code(), RuntimeErrorCode::CapabilityUndeclared);
    assert!(undeclared.message().contains("recovery"), "{undeclared}");
    assert_eq!(call_count(&runtime, &instance), 0);

    let (ok, _, error) = lua_invoke(&runtime, &instance, "echo", valid_echo_arguments());
    assert!(!ok, "undeclared Lua tool call must fail");
    assert!(
        error.contains("TOOL_DENIED") && error.contains("CAPABILITY_UNDECLARED"),
        "unexpected Lua tool error: {error}"
    );
    assert_eq!(call_count(&runtime, &instance), 0);

    let _subject = expect_ok(runtime.declare_plugin_capabilities(
        &instance,
        "lua.guard.app",
        CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
    ));
    let declared_only = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        valid_echo_arguments(),
    )));
    assert_eq!(declared_only.code(), RuntimeErrorCode::CapabilityDenied);
    assert_eq!(call_count(&runtime, &instance), 0);
    let effective = expect_ok(runtime.effective_plugin_capabilities(&instance, "lua.guard.app"));
    assert!(
        effective.is_empty(),
        "a declaration must not grant authority"
    );

    let grants = expect_ok(runtime.approve_plugin_capabilities(
        &instance,
        "lua.guard.app",
        [CapabilityGrant::ToolCall],
    ));
    assert!(grants.allows(&CapabilityRequest::ToolCall));
    let value = expect_ok(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        valid_echo_arguments(),
    )));
    assert_eq!(
        value.get("echoed"),
        Some(&HostValue::String("hello".to_owned()))
    );
    assert_eq!(call_count(&runtime, &instance), 1);

    let (ok, result, error) = lua_invoke(&runtime, &instance, "echo", valid_echo_arguments());
    assert!(ok, "granted Lua tool call must succeed: {error}");
    let result = match result {
        Some(result) => result,
        None => panic!("the granted Lua tool returned no value"),
    };
    assert_eq!(
        result.get("echoed"),
        Some(&HostValue::String("hello".to_owned()))
    );
    assert_eq!(call_count(&runtime, &instance), 2);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn invalid_arguments_are_model_facing_failures_with_recovery_and_no_side_effect() {
    let runtime = Runtime::without_provider();
    let instance = start(&runtime);
    grant_tool_call(&runtime, &instance, "lua.guard.app");

    let missing = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        HostValue::map([("mode".to_owned(), HostValue::String("read".to_owned()))]),
    )));
    assert_eq!(missing.code(), RuntimeErrorCode::InvalidArgument);
    assert!(missing
        .message()
        .contains("missing required property `text`"));
    assert!(missing.message().contains("recovery"));
    assert_eq!(call_count(&runtime, &instance), 0);

    let wrong_type = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        HostValue::map([
            ("text".to_owned(), HostValue::Integer(7)),
            ("mode".to_owned(), HostValue::String("read".to_owned())),
        ]),
    )));
    assert_eq!(wrong_type.code(), RuntimeErrorCode::InvalidArgument);
    assert!(wrong_type.message().contains("$.text"));
    assert!(wrong_type
        .message()
        .contains("expected string, got integer"));
    assert!(wrong_type.message().contains("recovery"));
    assert_eq!(call_count(&runtime, &instance), 0);

    let extra = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        HostValue::map([
            ("text".to_owned(), HostValue::String("hello".to_owned())),
            ("mode".to_owned(), HostValue::String("read".to_owned())),
            ("extra".to_owned(), HostValue::Bool(true)),
        ]),
    )));
    assert_eq!(extra.code(), RuntimeErrorCode::InvalidArgument);
    assert!(extra.message().contains("additionalProperties is false"));
    assert_eq!(call_count(&runtime, &instance), 0);

    let bad_item = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        HostValue::map([
            ("text".to_owned(), HostValue::String("hello".to_owned())),
            ("mode".to_owned(), HostValue::String("read".to_owned())),
            (
                "tags".to_owned(),
                HostValue::array([HostValue::String("ok".to_owned()), HostValue::Integer(1)]),
            ),
        ]),
    )));
    assert_eq!(bad_item.code(), RuntimeErrorCode::InvalidArgument);
    assert!(bad_item.message().contains("$.tags[1]"));
    assert_eq!(call_count(&runtime, &instance), 0);

    let non_object = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        HostValue::array([HostValue::String("hello".to_owned())]),
    )));
    assert_eq!(non_object.code(), RuntimeErrorCode::InvalidArgument);
    assert!(non_object.message().contains("JSON object"));
    assert!(non_object.message().contains("recovery"));
    assert_eq!(call_count(&runtime, &instance), 0);

    let bad_lua_arguments = HostValue::map([
        ("text".to_owned(), HostValue::Integer(7)),
        ("mode".to_owned(), HostValue::String("read".to_owned())),
    ]);
    let (ok, _, error) = lua_invoke(&runtime, &instance, "echo", bad_lua_arguments);
    assert!(!ok, "invalid Lua tool arguments must fail");
    assert!(
        error.contains("TOOL_INVALID_ARGUMENTS"),
        "unexpected Lua tool error: {error}"
    );
    assert!(
        error.contains("$.text"),
        "unexpected Lua tool error: {error}"
    );
    assert_eq!(call_count(&runtime, &instance), 0);

    let value = expect_ok(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        valid_echo_arguments(),
    )));
    assert_eq!(
        value.get("echoed"),
        Some(&HostValue::String("hello".to_owned()))
    );
    assert_eq!(call_count(&runtime, &instance), 1);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn unknown_tools_and_malformed_names_reject_before_lua_runs() {
    let runtime = Runtime::without_provider();
    let instance = start(&runtime);
    grant_tool_call(&runtime, &instance, "lua.guard.app");

    let unknown = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "missing",
        valid_echo_arguments(),
    )));
    assert_eq!(unknown.code(), RuntimeErrorCode::ToolFailed);
    assert!(unknown.message().contains("not registered or active"));
    assert!(unknown.message().contains("tool_definitions"));
    assert_eq!(call_count(&runtime, &instance), 0);

    let (ok, _, error) = lua_invoke(&runtime, &instance, "missing", valid_echo_arguments());
    assert!(!ok, "an unknown Lua tool call must fail");
    assert!(
        error.contains("TOOL_NOT_FOUND"),
        "unexpected Lua tool error: {error}"
    );
    assert_eq!(call_count(&runtime, &instance), 0);

    let malformed_name = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "",
        valid_echo_arguments(),
    )));
    assert_eq!(malformed_name.code(), RuntimeErrorCode::InvalidArgument);
    assert_eq!(call_count(&runtime, &instance), 0);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn foreign_identity_and_cancellation_reject_before_lua_runs() {
    let runtime = Runtime::without_provider();
    let first = start(&runtime);
    let second = start(&runtime);
    grant_tool_call(&runtime, &first, "lua.guard.app");
    grant_tool_call(&runtime, &second, "lua.guard.app");
    let generation = expect_ok(runtime.capability_subject(&first, "lua.guard.app"))
        .generation()
        .to_string();

    let context_for_second = CallContext::new()
        .with_app("lua.guard.app")
        .with_instance(second.as_str())
        .with_plugin("lua.guard.app");
    expect_code(
        block_on(runtime.invoke_tool_with_context(
            &first,
            &context_for_second,
            "echo",
            valid_echo_arguments(),
        )),
        RuntimeErrorCode::CapabilityDenied,
        "foreign instance identity",
    );
    assert_eq!(call_count(&runtime, &first), 0);
    assert_eq!(call_count(&runtime, &second), 0);

    let wrong_plugin = CallContext::new()
        .with_app("lua.guard.app")
        .with_instance(first.as_str())
        .with_plugin("lua.guard.other");
    expect_code(
        block_on(runtime.invoke_tool_with_context(
            &first,
            &wrong_plugin,
            "echo",
            valid_echo_arguments(),
        )),
        RuntimeErrorCode::CapabilityDenied,
        "foreign plugin identity",
    );
    assert_eq!(call_count(&runtime, &first), 0);

    let wrong_app = CallContext::new()
        .with_app("lua.guard.other")
        .with_instance(first.as_str())
        .with_plugin("lua.guard.app");
    expect_code(
        block_on(runtime.invoke_tool_with_context(
            &first,
            &wrong_app,
            "echo",
            valid_echo_arguments(),
        )),
        RuntimeErrorCode::CapabilityDenied,
        "foreign app identity",
    );
    assert_eq!(call_count(&runtime, &first), 0);

    expect_code(
        block_on(runtime.invoke_tool_with_context(
            &first,
            &CallContext::new(),
            "echo",
            valid_echo_arguments(),
        )),
        RuntimeErrorCode::CapabilityDenied,
        "missing caller identity",
    );
    assert_eq!(call_count(&runtime, &first), 0);

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled_context = CallContext::new()
        .with_app("lua.guard.app")
        .with_instance(first.as_str())
        .with_plugin("lua.guard.app")
        .with_activation_generation(generation.clone())
        .with_cancellation(cancellation);
    expect_code(
        block_on(runtime.invoke_tool_with_context(
            &first,
            &cancelled_context,
            "echo",
            valid_echo_arguments(),
        )),
        RuntimeErrorCode::Cancelled,
        "cancelled caller context",
    );
    assert_eq!(call_count(&runtime, &first), 0);

    let valid_context = CallContext::new()
        .with_app("lua.guard.app")
        .with_instance(first.as_str())
        .with_plugin("lua.guard.app")
        .with_activation_generation(generation);
    let value = expect_ok(block_on(runtime.invoke_tool_with_context(
        &first,
        &valid_context,
        "echo",
        valid_echo_arguments(),
    )));
    assert_eq!(
        value.get("echoed"),
        Some(&HostValue::String("hello".to_owned()))
    );
    assert_eq!(call_count(&runtime, &first), 1);
    assert_eq!(call_count(&runtime, &second), 0);
    expect_ok(block_on(runtime.stop_app(&first)));
    expect_ok(block_on(runtime.stop_app(&second)));
}

#[test]
fn revocation_and_stop_reject_further_calls_before_lua_runs() {
    let runtime = Runtime::without_provider();
    let instance = start(&runtime);
    grant_tool_call(&runtime, &instance, "lua.guard.app");
    let _value = expect_ok(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        valid_echo_arguments(),
    )));
    assert_eq!(call_count(&runtime, &instance), 1);

    assert_eq!(
        expect_ok(runtime.revoke_plugin_capabilities(&instance, "lua.guard.app")),
        1
    );
    assert_eq!(
        expect_ok(runtime.revoke_plugin_capabilities(&instance, "lua.guard.app")),
        0
    );

    let revoked = expect_err(block_on(runtime.invoke_tool(
        &instance,
        "echo",
        valid_echo_arguments(),
    )));
    assert_eq!(revoked.code(), RuntimeErrorCode::CapabilityRevoked);
    assert!(revoked.message().contains("recovery"));
    assert_eq!(call_count(&runtime, &instance), 1);

    let (ok, _, error) = lua_invoke(&runtime, &instance, "echo", valid_echo_arguments());
    assert!(!ok, "a revoked Lua tool call must fail");
    assert!(
        error.contains("TOOL_DENIED") && error.contains("CAPABILITY_REVOKED"),
        "unexpected Lua tool error: {error}"
    );
    assert_eq!(call_count(&runtime, &instance), 1);

    expect_code(
        runtime.declare_plugin_capabilities(
            &instance,
            "lua.guard.app",
            CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
        ),
        RuntimeErrorCode::CapabilityRevoked,
        "declaring a revoked activation",
    );
    expect_code(
        runtime.approve_plugin_capabilities(
            &instance,
            "lua.guard.app",
            [CapabilityGrant::ToolCall],
        ),
        RuntimeErrorCode::CapabilityRevoked,
        "approving a revoked activation",
    );

    let report = expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(report.scope_closed());
    assert_eq!(report.remaining_tools(), 0);
    expect_code(
        block_on(runtime.invoke_tool(&instance, "echo", valid_echo_arguments())),
        RuntimeErrorCode::InstanceNotFound,
        "invoking after stop",
    );
}

#[test]
fn unsupported_tool_schema_fails_activation_before_any_tool_is_listed() {
    const MALFORMED_SCHEMA_SOURCE: &str = r#"
freya.tools.register({
    name = "bad-schema",
    description = "Declares an unsupported schema keyword",
    input_schema = {
        type = "object",
        properties = {
            text = { type = "string", pattern = ".*" }
        }
    }
}, function(arguments)
    return { echoed = arguments.text }
end)
"#;
    let runtime = Runtime::without_provider();
    let app = LuaPackage::new("lua.guard.app", "1.0.0").with_source(PackageSource::inline(
        r#"freya.app.command("run", function() return { ready = true } end)"#,
        "@lua.guard.app/init.lua",
    ));
    let plugin = LuaPackage::new("lua.guard.bad", "1.0.0").with_source(PackageSource::inline(
        MALFORMED_SCHEMA_SOURCE,
        "@lua.guard.bad/init.lua",
    ));
    let error = expect_err(block_on(runtime.start_app(app, vec![plugin])));
    assert_eq!(error.code(), RuntimeErrorCode::KernelFailed);
    assert!(
        error.message().contains("REGISTRATION_INVALID")
            && error.message().contains("unsupported or malformed"),
        "unexpected start error: {error}"
    );
}

trait DirectProbe: Send + Sync {}

impl Capability for dyn DirectProbe {
    const NAME: &'static str = "freya.tool_dispatch.test.direct_probe";
}

const DIRECT_PROBE_SLOT: CapabilitySlot = <dyn DirectProbe as Capability>::SLOT;
static DIRECT_PROBE_WHITELIST: &[CapabilitySlot] = &[DIRECT_PROBE_SLOT];

struct DirectProbeValue;

impl DirectProbe for DirectProbeValue {}

struct DirectBindingTool;

#[async_trait::async_trait]
impl Tool for DirectBindingTool {
    fn definition(&self) -> ToolDefinition {
        let name = match ToolName::new("direct-probe") {
            Ok(name) => name,
            Err(error) => panic!("the test tool name must be valid: {error}"),
        };
        ToolDefinition {
            name,
            description: "A trusted local tool using a static capability slot".to_owned(),
            input_schema: serde_json::json!({ "type": "object" }),
        }
    }

    fn needs(&self) -> &'static [CapabilitySlot] {
        DIRECT_PROBE_WHITELIST
    }

    async fn execute(
        &self,
        binding: Binding<'_>,
        _arguments: &ToolArguments,
    ) -> purr_kit::Result<Content> {
        let _probe = binding.get::<dyn DirectProbe>()?;
        Ok(Content::text("{\"direct\":true}"))
    }
}

#[test]
fn source_lua_tools_and_direct_binding_tools_never_mix_authority_paths() {
    let broker_mediated = ToolCapabilityPath::BrokerMediated;
    assert!(broker_mediated.is_broker_mediated());
    assert!(broker_mediated.direct_binding_slots().is_empty());

    let direct_binding = ToolCapabilityPath::DirectBinding(DIRECT_PROBE_WHITELIST);
    assert!(!direct_binding.is_broker_mediated());
    assert_eq!(
        direct_binding.direct_binding_slots(),
        DIRECT_PROBE_WHITELIST
    );
    assert_ne!(broker_mediated, direct_binding);

    let mut registry = Registry::new();
    let _registered = registry.register(Arc::new(DirectBindingTool));
    let name = expect_ok(ToolName::new("direct-probe"));
    let arguments = ToolArguments::empty();

    let empty = CapSet::new();
    let without_slots = expect_err(block_on(registry.call(&name, &empty.view(), &arguments)));
    assert_eq!(without_slots.kind, purr_kit::ErrorKind::Unsupported);

    let mut static_slots = CapSet::new();
    let _provided = static_slots.provide::<dyn DirectProbe>(Arc::new(DirectProbeValue));
    let content = expect_ok(block_on(registry.call(
        &name,
        &static_slots.view(),
        &arguments,
    )));
    assert_eq!(content.as_text(), "{\"direct\":true}");

    let scope = freya_kernel::Scope::new_root();
    let subject = expect_ok(freya_runtime::CapabilitySubject::from_call_context(
        &CallContext::new()
            .with_app("lua.guard.app")
            .with_instance("freya.instance.direct")
            .with_plugin("lua.guard.app"),
        freya_kernel::Generation::allocate(),
        scope.id(),
    ));
    let mut broker = freya_runtime::HostCapabilityBroker::new();
    expect_ok(broker.declare(
        &subject,
        CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
    ));
    let _approved = expect_ok(broker.approve(&subject, [CapabilityGrant::ToolCall]));
    let grant = expect_ok(broker.check(&subject, &CapabilityRequest::ToolCall));
    assert_eq!(grant, CapabilityGrant::ToolCall);
    assert!(
        DIRECT_PROBE_WHITELIST
            .iter()
            .all(|slot| slot.name() != grant.as_str()),
        "a broker tool-call grant must never become a direct purr-kit capability slot"
    );
    assert!(
        broker_mediated.direct_binding_slots().is_empty(),
        "broker-mediated Lua tools must not receive direct binding slots"
    );
}
