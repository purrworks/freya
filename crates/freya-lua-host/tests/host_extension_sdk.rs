//! Integration tests for the live `freya.prompt.collect`, `freya.hooks.invoke`
//! and `freya.services.call` Lua SDK seams.

mod common;

use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue,
    LuaBackendHookMode, LuaHost, LuaHostError, LuaHostErrorCode, RealmLimits, ValueLimits,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedContext {
    app: Option<String>,
    instance: Option<String>,
    run: Option<String>,
    plugin: Option<String>,
}

impl RecordedContext {
    fn from_context(context: &CallContext) -> Self {
        Self {
            app: context.app_id().map(str::to_owned),
            instance: context.instance_id().map(str::to_owned),
            run: context.run_id().map(str::to_owned),
            plugin: context.plugin_id().map(str::to_owned),
        }
    }
}

struct RecordingDispatcher {
    contexts: Mutex<Vec<RecordedContext>>,
    result: Result<HostValue, LuaHostError>,
}

impl RecordingDispatcher {
    fn new(result: Result<HostValue, LuaHostError>) -> Self {
        Self {
            contexts: Mutex::new(Vec::new()),
            result,
        }
    }

    fn contexts(&self) -> Vec<RecordedContext> {
        lock(&self.contexts).clone()
    }

    fn record(&self, context: &CallContext) {
        lock(&self.contexts).push(RecordedContext::from_context(context));
    }
}

impl HostDispatcher for RecordingDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "no model provider",
        ))
    }

    fn invoke_tool(
        &self,
        _name: &str,
        _arguments: &HostValue,
        _context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "no tool registry",
        ))
    }

    fn collect_prompt_sections(
        &self,
        _context_value: HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        self.record(context);
        self.result.clone()
    }

    fn invoke_backend_hook(
        &self,
        _name: String,
        _mode: LuaBackendHookMode,
        _payload: HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        self.record(context);
        self.result.clone()
    }

    fn call_service(
        &self,
        _name: String,
        _arguments: HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        self.record(context);
        self.result.clone()
    }
}

fn full_context() -> CallContext {
    CallContext::new()
        .with_app("sdk.app")
        .with_instance("sdk.instance")
        .with_run("sdk.run")
        .with_plugin("sdk.plugin")
}

#[test]
fn the_default_dispatcher_reports_all_three_extension_seams_unavailable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    for source in [
        "return freya.prompt.collect()",
        "return freya.hooks.invoke(\"before_turn\", \"observe\", {})",
        "return freya.services.call(\"test.service\")",
    ] {
        let error = expect_err(block_on(realm.eval(
            source,
            "@test/extensions/unavailable",
            full_context(),
        )));
        assert_eq!(error.code(), LuaHostErrorCode::HostUnavailable, "{source}");
    }
    realm.shutdown();
}

#[test]
fn live_extension_calls_carry_the_rust_owned_context_and_return_bounded_values() {
    let result = HostValue::map([
        ("ok".to_owned(), HostValue::Bool(true)),
        (
            "items".to_owned(),
            HostValue::Array(vec![HostValue::Integer(7)]),
        ),
    ]);
    let dispatcher = Arc::new(RecordingDispatcher::new(Ok(result)));
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let context = full_context();
    let value = expect_ok(block_on(realm.eval(
        r#"
        local context = { input = "hello" }
        local sections = freya.prompt.collect(context)
        local hook = freya.hooks.invoke("before_turn", "transform", { value = 1 })
        local service = freya.services.call("test.service", { arg = true })
        return {
            section_ok = sections.ok,
            hook_ok = hook.ok,
            service_ok = service.ok,
            item = sections.items[1],
            hook_item = hook.items[1],
            service_item = service.items[1],
        }
        "#,
        "@test/extensions/live",
        context.clone(),
    )));
    for field in ["section_ok", "hook_ok", "service_ok"] {
        assert_eq!(value.get(field), Some(&HostValue::Bool(true)), "{field}");
    }
    assert_eq!(value.get("item"), Some(&HostValue::Integer(7)));
    assert_eq!(value.get("hook_item"), Some(&HostValue::Integer(7)));
    assert_eq!(value.get("service_item"), Some(&HostValue::Integer(7)));
    let contexts = dispatcher.contexts();
    assert_eq!(contexts.len(), 3);
    for recorded in contexts {
        assert_eq!(recorded, RecordedContext::from_context(&context));
    }
    realm.shutdown();
}

#[test]
fn omitted_service_arguments_and_invalid_modes_fail_predictably() {
    let dispatcher = Arc::new(RecordingDispatcher::new(Ok(HostValue::Null)));
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        "local value = freya.services.call(\"test.service\")\nreturn { is_nil = value == nil }",
        "@test/extensions/service-nil",
        full_context(),
    )));
    assert_eq!(value.get("is_nil"), Some(&HostValue::Bool(true)));
    assert_eq!(dispatcher.contexts().len(), 1);

    let error = expect_err(block_on(realm.eval(
        "return freya.hooks.invoke(\"before_turn\", \"notify\", {})",
        "@test/extensions/hooks-mode",
        full_context(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

    let error = expect_err(block_on(realm.eval(
        "return freya.services.call(\"\", {})",
        "@test/extensions/service-name",
        full_context(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ServiceRejected);
    assert_eq!(
        dispatcher.contexts().len(),
        1,
        "invalid calls must not reach the host dispatcher"
    );
    realm.shutdown();
}

#[test]
fn cancelled_and_host_failed_extension_calls_keep_structured_codes() {
    let dispatcher = Arc::new(RecordingDispatcher::new(Err(LuaHostError::new(
        LuaHostErrorCode::ServiceRejected,
        "the caller package did not declare the dependency",
    ))));
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let error = expect_err(block_on(realm.eval(
        "return freya.services.call(\"test.service\")",
        "@test/extensions/cancelled",
        full_context().with_cancellation(cancellation),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(dispatcher.contexts().is_empty());

    let error = expect_err(block_on(realm.eval(
        "return freya.services.call(\"test.service\")",
        "@test/extensions/rejected",
        full_context(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ServiceRejected);
    assert!(error.message().contains("declare the dependency"));

    let error = expect_err(block_on(realm.eval(
        "return freya.prompt.collect()",
        "@test/extensions/rejected-prompt",
        full_context(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ServiceRejected);
    realm.shutdown();
}

#[test]
fn extension_results_are_bounded_by_realm_value_limits_and_modules_are_immutable() {
    let limits = RealmLimits {
        value_limits: ValueLimits::new(2, 2, 4),
        ..RealmLimits::default()
    };
    let dispatcher = Arc::new(RecordingDispatcher::new(Ok(HostValue::String(
        "too long".to_owned(),
    ))));
    let host = expect_ok(LuaHost::with_limits(dispatcher, limits));
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "return freya.prompt.collect()",
        "@test/extensions/limits",
        full_context(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    realm.shutdown();

    let dispatcher = Arc::new(RecordingDispatcher::new(Ok(HostValue::Null)));
    let host = LuaHost::new(dispatcher);
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        local service_write = pcall(function()
            freya.services.call = function() return "forged" end
        end)
        local services_write = pcall(function()
            freya.services = { call = function() return "forged" end }
        end)
        return {
            collect_type = type(freya.prompt.collect),
            invoke_type = type(freya.hooks.invoke),
            call_type = type(freya.services.call),
            service_write = service_write,
            services_write = services_write,
            metatable = getmetatable(freya.services),
        }
        "#,
        "@test/extensions/immutable",
        full_context(),
    )));
    assert_eq!(
        value.get("collect_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(
        value.get("invoke_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(
        value.get("call_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(value.get("service_write"), Some(&HostValue::Bool(false)));
    assert_eq!(value.get("services_write"), Some(&HostValue::Bool(false)));
    assert_eq!(
        value.get("metatable"),
        Some(&HostValue::String("freya.services".to_owned()))
    );
    realm.shutdown();
}
