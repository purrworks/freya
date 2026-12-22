//! Typed Lua UI view and action invocation on the realm owner thread.

mod common;

use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue, LuaHost,
    LuaHostError, LuaHostErrorCode, LuaRegistrations, PackageSource, RealmHandle, RealmLimits,
    ValueLimits,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

const UI_ENTRY: &str = r#"
freya.ui.view("chat.main", { slot = "main", title = "Chat" }, function(arguments)
    return {
        kind = "text",
        text = arguments.text,
        count = arguments.count
    }
end)
freya.ui.action("chat.main", "send", function(arguments)
    return { sent = arguments.text, accepted = true }
end)
"#;

fn load_entry(realm: &RealmHandle, source: &str) -> Result<LuaRegistrations, LuaHostError> {
    block_on(realm.load(
        &PackageSource::inline(source, "@test/ui/invocation.lua"),
        CallContext::new(),
    ))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedInvalidation {
    view_id: String,
    app_id: Option<String>,
    instance_id: Option<String>,
    plugin_id: Option<String>,
}

#[derive(Default)]
struct RecordingDispatcher {
    invalidations: Mutex<Vec<RecordedInvalidation>>,
}

impl RecordingDispatcher {
    fn invalidations(&self) -> Vec<RecordedInvalidation> {
        lock(&self.invalidations).clone()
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
            "the recording dispatcher has no model provider",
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
            "the recording dispatcher has no tool registry",
        ))
    }

    fn invalidate_ui(&self, view_id: &str, context: &CallContext) -> Result<(), LuaHostError> {
        lock(&self.invalidations).push(RecordedInvalidation {
            view_id: view_id.to_owned(),
            app_id: context.app_id().map(str::to_owned),
            instance_id: context.instance_id().map(str::to_owned),
            plugin_id: context.plugin_id().map(str::to_owned),
        });
        Ok(())
    }
}

struct CancelledDispatcher;

impl HostDispatcher for CancelledDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the cancelled dispatcher has no model provider",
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
            "the cancelled dispatcher has no tool registry",
        ))
    }

    fn invalidate_ui(&self, _view_id: &str, _context: &CallContext) -> Result<(), LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the UI invalidation was cancelled",
        ))
    }
}

#[test]
fn view_and_action_callbacks_return_host_values_through_typed_invocation() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(&realm, UI_ENTRY));

    let arguments = HostValue::map([
        ("text".to_owned(), HostValue::String("hello".to_owned())),
        ("count".to_owned(), HostValue::Integer(2)),
    ]);
    let rendered = expect_ok(block_on(realm.render_view(
        registrations.views[0].callback,
        arguments,
        CallContext::new(),
    )));
    assert_eq!(
        rendered.get("kind"),
        Some(&HostValue::String("text".to_owned()))
    );
    assert_eq!(
        rendered.get("text"),
        Some(&HostValue::String("hello".to_owned()))
    );
    assert_eq!(rendered.get("count").and_then(HostValue::as_i64), Some(2));

    let arguments = HostValue::map([("text".to_owned(), HostValue::String("payload".to_owned()))]);
    let result = expect_ok(block_on(realm.invoke_ui_action(
        registrations.actions[0].callback,
        arguments,
        CallContext::new(),
    )));
    assert_eq!(
        result.get("sent"),
        Some(&HostValue::String("payload".to_owned()))
    );
    assert_eq!(result.get("accepted"), Some(&HostValue::Bool(true)));
    realm.shutdown();
}

#[test]
fn ui_action_payloads_outside_realm_value_limits_are_rejected_before_lua_runs() {
    let limits = RealmLimits {
        value_limits: ValueLimits::new(2, 2, 8),
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_limits(test_dispatcher(), limits));
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(&realm, UI_ENTRY));
    let callback = registrations.actions[0].callback;

    let deep = HostValue::Array(vec![HostValue::Array(vec![HostValue::Array(vec![
        HostValue::Null,
    ])])]);
    let oversized = HostValue::String("123456789".to_owned());
    let too_many = HostValue::Array(vec![HostValue::Null, HostValue::Null, HostValue::Null]);
    let too_many_keys = HostValue::map([
        ("a".to_owned(), HostValue::Null),
        ("b".to_owned(), HostValue::Null),
        ("c".to_owned(), HostValue::Null),
    ]);
    for (payload, code) in [
        (deep, LuaHostErrorCode::ValueLimitExceeded),
        (oversized, LuaHostErrorCode::ValueLimitExceeded),
        (too_many, LuaHostErrorCode::ValueLimitExceeded),
        (too_many_keys, LuaHostErrorCode::ValueLimitExceeded),
        (
            HostValue::map([("text".to_owned(), HostValue::Float(f64::NAN))]),
            LuaHostErrorCode::ValueInvalid,
        ),
    ] {
        let error = expect_err(block_on(realm.invoke_ui_action(
            callback,
            payload,
            CallContext::new(),
        )));
        assert_eq!(error.code(), code);
    }

    let result = expect_ok(block_on(realm.invoke_ui_action(
        callback,
        HostValue::map([("text".to_owned(), HostValue::String("hello".to_owned()))]),
        CallContext::new(),
    )));
    assert_eq!(
        result.get("sent"),
        Some(&HostValue::String("hello".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn typed_ui_invocation_propagates_the_call_context_to_host_capabilities() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host_dispatcher: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host_dispatcher);
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.ui.view("chat.main", { slot = "main" }, function(arguments)
            freya.ui.invalidate("chat.main")
            return { echoed = arguments.text }
        end)
        "#,
    ));
    let context = CallContext::new()
        .with_app("chat.app")
        .with_instance("chat.instance")
        .with_plugin("chat.plugin");
    let arguments = HostValue::map([("text".to_owned(), HostValue::String("hi".to_owned()))]);
    let rendered = expect_ok(block_on(realm.render_view(
        registrations.views[0].callback,
        arguments,
        context,
    )));
    assert_eq!(
        rendered.get("echoed"),
        Some(&HostValue::String("hi".to_owned()))
    );
    assert_eq!(
        dispatcher.invalidations(),
        vec![RecordedInvalidation {
            view_id: "chat.main".to_owned(),
            app_id: Some("chat.app".to_owned()),
            instance_id: Some("chat.instance".to_owned()),
            plugin_id: Some("chat.plugin".to_owned()),
        }]
    );
    realm.shutdown();
}

#[test]
fn missing_ui_callbacks_report_typed_not_found_codes() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(&realm, UI_ENTRY));
    let missing = registrations.views[0].callback + 1000;

    let view_error = expect_err(block_on(realm.render_view(
        missing,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(view_error.code(), LuaHostErrorCode::UiViewNotFound);
    assert_eq!(view_error.code().as_str(), "UI_VIEW_NOT_FOUND");
    assert!(view_error.message().contains("not registered"));

    let action_error = expect_err(block_on(realm.invoke_ui_action(
        missing,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(action_error.code(), LuaHostErrorCode::UiActionNotFound);
    assert_eq!(action_error.code().as_str(), "UI_ACTION_NOT_FOUND");
    assert!(action_error.message().contains("not registered"));

    let plain_error = expect_err(block_on(realm.call_callback(
        missing,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(plain_error.code(), LuaHostErrorCode::CallbackNotFound);
    realm.shutdown();
}

#[test]
fn lua_errors_in_ui_callbacks_map_to_typed_failed_codes() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.ui.view("chat.broken", { slot = "main" }, function()
            error("view boom")
        end)
        freya.ui.view("chat.ok", { slot = "main" }, function()
            return { ok = true }
        end)
        freya.ui.action("chat.broken", "explode", function()
            error("action boom")
        end)
        "#,
    ));

    let view_error = expect_err(block_on(realm.render_view(
        registrations.views[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(view_error.code(), LuaHostErrorCode::UiViewFailed);
    assert_eq!(view_error.code().as_str(), "UI_VIEW_FAILED");
    assert!(
        view_error.message().contains("view boom"),
        "the Lua error text was lost: {}",
        view_error.message()
    );

    let action_error = expect_err(block_on(realm.invoke_ui_action(
        registrations.actions[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(action_error.code(), LuaHostErrorCode::UiActionFailed);
    assert_eq!(action_error.code().as_str(), "UI_ACTION_FAILED");
    assert!(
        action_error.message().contains("action boom"),
        "the Lua error text was lost: {}",
        action_error.message()
    );

    let rendered = expect_ok(block_on(realm.render_view(
        registrations.views[1].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(rendered.get("ok"), Some(&HostValue::Bool(true)));
    realm.shutdown();
}

#[test]
fn invalid_ui_callback_returns_fail_without_breaking_the_realm() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.ui.view("chat.function", { slot = "main" }, function()
            return function() end
        end)
        freya.ui.view("chat.cycle", { slot = "main" }, function()
            local value = {}
            value.self = value
            return value
        end)
        freya.ui.view("chat.ok", { slot = "main" }, function()
            return { ok = true }
        end)
        freya.ui.action("chat.function", "return_function", function()
            return function() end
        end)
        freya.ui.action("chat.function", "return_cycle", function()
            local value = {}
            value.self = value
            return value
        end)
        "#,
    ));

    let function_error = expect_err(block_on(realm.render_view(
        registrations.views[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(function_error.code(), LuaHostErrorCode::UiViewFailed);
    assert!(
        function_error.message().contains("function"),
        "the invalid return reason was lost: {}",
        function_error.message()
    );

    let cycle_error = expect_err(block_on(realm.render_view(
        registrations.views[1].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(cycle_error.code(), LuaHostErrorCode::UiViewFailed);
    assert!(
        cycle_error.message().contains("cycle"),
        "the invalid return reason was lost: {}",
        cycle_error.message()
    );

    let action_function_error = expect_err(block_on(realm.invoke_ui_action(
        registrations.actions[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(
        action_function_error.code(),
        LuaHostErrorCode::UiActionFailed
    );
    let action_cycle_error = expect_err(block_on(realm.invoke_ui_action(
        registrations.actions[1].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(action_cycle_error.code(), LuaHostErrorCode::UiActionFailed);

    let rendered = expect_ok(block_on(realm.render_view(
        registrations.views[2].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(rendered.get("ok"), Some(&HostValue::Bool(true)));
    let value = expect_ok(block_on(realm.eval(
        "return 'alive'",
        "@test/ui/alive",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::String("alive".to_owned()));
    realm.shutdown();
}

#[test]
fn a_cancelled_context_reports_cancelled_before_the_ui_callback_runs() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host_dispatcher: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host_dispatcher);
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.ui.view("chat.main", { slot = "main" }, function()
            freya.ui.invalidate("chat.main")
            return { ok = true }
        end)
        freya.ui.action("chat.main", "send", function()
            freya.ui.invalidate("chat.main")
            return { sent = true }
        end)
        "#,
    ));
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let context = CallContext::new().with_cancellation(cancellation);

    let view_error = expect_err(block_on(realm.render_view(
        registrations.views[0].callback,
        HostValue::Null,
        context.clone(),
    )));
    assert_eq!(view_error.code(), LuaHostErrorCode::Cancelled);
    let action_error = expect_err(block_on(realm.invoke_ui_action(
        registrations.actions[0].callback,
        HostValue::Null,
        context,
    )));
    assert_eq!(action_error.code(), LuaHostErrorCode::Cancelled);
    assert!(
        dispatcher.invalidations().is_empty(),
        "a cancelled invocation must not reach the host dispatcher"
    );

    let rendered = expect_ok(block_on(realm.render_view(
        registrations.views[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(rendered.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(dispatcher.invalidations().len(), 1);
    realm.shutdown();
}

#[test]
fn host_cancellation_inside_a_ui_callback_keeps_the_cancelled_code() {
    let host = LuaHost::new(Arc::new(CancelledDispatcher));
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.ui.view("chat.main", { slot = "main" }, function()
            freya.ui.invalidate("chat.main")
            return { ok = true }
        end)
        "#,
    ));
    let error = expect_err(block_on(realm.render_view(
        registrations.views[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(
        error.message().contains("cancelled"),
        "the cancellation reason was lost: {}",
        error.message()
    );
    realm.shutdown();
}

#[test]
fn a_closed_realm_rejects_ui_invocations_with_realm_closed() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(&realm, UI_ENTRY));
    realm.close();

    let view_error = expect_err(block_on(realm.render_view(
        registrations.views[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(view_error.code(), LuaHostErrorCode::RealmClosed);
    let action_error = expect_err(block_on(realm.invoke_ui_action(
        registrations.actions[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(action_error.code(), LuaHostErrorCode::RealmClosed);
    realm.shutdown();
}

#[test]
fn an_instruction_limit_in_a_ui_callback_terminates_the_realm_with_instruction_limit() {
    let limits = RealmLimits {
        max_instructions: 20_000,
        instruction_check_interval: 200,
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_limits(test_dispatcher(), limits));
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.ui.view("chat.loop", { slot = "main" }, function()
            while true do end
        end)
        "#,
    ));

    let error = expect_err(block_on(realm.render_view(
        registrations.views[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::InstructionLimit);
    assert!(realm.is_failed());

    let late = expect_err(block_on(realm.render_view(
        registrations.views[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(late.code(), LuaHostErrorCode::RealmFailed);
    realm.shutdown();
}
