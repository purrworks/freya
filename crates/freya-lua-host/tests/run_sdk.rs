//! `freya.run` identity accessors and the `HostDispatcher::take_run_input`
//! seam.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue, LuaHost,
    LuaHostError, LuaHostErrorCode, RealmLimits, RealmTrustMode, ValueLimits,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedTake {
    app_id: Option<String>,
    instance_id: Option<String>,
    run_id: Option<String>,
    plugin_id: Option<String>,
}

impl RecordedTake {
    fn from_context(context: &CallContext) -> Self {
        Self {
            app_id: context.app_id().map(str::to_owned),
            instance_id: context.instance_id().map(str::to_owned),
            run_id: context.run_id().map(str::to_owned),
            plugin_id: context.plugin_id().map(str::to_owned),
        }
    }
}

struct QueueDispatcher {
    inputs: Mutex<VecDeque<HostValue>>,
    contexts: Mutex<Vec<RecordedTake>>,
    cancel_on_take: Option<Cancellation>,
}

impl QueueDispatcher {
    fn new(inputs: impl IntoIterator<Item = HostValue>) -> Self {
        Self {
            inputs: Mutex::new(inputs.into_iter().collect()),
            contexts: Mutex::new(Vec::new()),
            cancel_on_take: None,
        }
    }

    fn cancelling_on_take(input: HostValue, cancellation: Cancellation) -> Self {
        Self {
            inputs: Mutex::new(VecDeque::from([input])),
            contexts: Mutex::new(Vec::new()),
            cancel_on_take: Some(cancellation),
        }
    }

    fn contexts(&self) -> Vec<RecordedTake> {
        lock(&self.contexts).clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl HostDispatcher for QueueDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the queue dispatcher has no model provider",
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
            "the queue dispatcher has no tool registry",
        ))
    }

    fn take_run_input(&self, context: &CallContext) -> Result<Option<HostValue>, LuaHostError> {
        lock(&self.contexts).push(RecordedTake::from_context(context));
        if let Some(cancellation) = &self.cancel_on_take {
            cancellation.cancel();
        }
        Ok(lock(&self.inputs).pop_front())
    }
}

struct FailingDispatcher {
    code: LuaHostErrorCode,
    message: &'static str,
}

impl HostDispatcher for FailingDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the failing dispatcher has no model provider",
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
            "the failing dispatcher has no tool registry",
        ))
    }

    fn take_run_input(&self, _context: &CallContext) -> Result<Option<HostValue>, LuaHostError> {
        Err(LuaHostError::new(self.code, self.message))
    }
}

fn full_context() -> CallContext {
    CallContext::new()
        .with_app("run.app")
        .with_instance("run.instance")
        .with_run("run.identity.1")
        .with_plugin("run.plugin")
}

#[test]
fn run_id_comes_from_the_rust_context_and_is_nil_without_a_run() {
    let dispatcher = Arc::new(QueueDispatcher::new([]));
    let host = LuaHost::new(dispatcher);
    let realm = expect_ok(host.start_realm());

    let value = expect_ok(block_on(realm.eval(
        r#"
        local id = freya.run.id()
        local ok_arg, arg_value = pcall(function()
            return freya.run.id("run.forged")
        end)
        return {
            id = id,
            kind = type(id),
            arg_ok = ok_arg,
            arg_value = arg_value,
        }
        "#,
        "@test/run/id",
        full_context(),
    )));
    assert_eq!(
        value.get("id"),
        Some(&HostValue::String("run.identity.1".to_owned()))
    );
    assert_eq!(
        value.get("kind"),
        Some(&HostValue::String("string".to_owned()))
    );
    assert_ne!(
        value.get("arg_value"),
        Some(&HostValue::String("run.forged".to_owned())),
        "a Lua argument must never spoof the run identity: {value:?}"
    );

    let no_run = expect_ok(block_on(
        realm.eval(
            "return { id = freya.run.id(), kind = type(freya.run.id()) }",
            "@test/run/id-none",
            CallContext::new()
                .with_app("run.app")
                .with_instance("run.instance")
                .with_plugin("run.plugin"),
        ),
    ));
    assert_eq!(no_run.get("id"), None);
    assert_eq!(
        no_run.get("kind"),
        Some(&HostValue::String("nil".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn take_input_drains_queued_values_in_fifo_order_with_caller_context() {
    let third = HostValue::map([
        ("kind".to_owned(), HostValue::String("steer".to_owned())),
        (
            "tags".to_owned(),
            HostValue::Array(vec![
                HostValue::String("a".to_owned()),
                HostValue::Integer(1),
            ]),
        ),
    ]);
    let dispatcher = Arc::new(QueueDispatcher::new([
        HostValue::String("focus on tests".to_owned()),
        HostValue::Integer(2),
        third.clone(),
    ]));
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let context = full_context();

    let value = expect_ok(block_on(realm.eval(
        r#"
        local first = freya.run.take_input()
        local second = freya.run.take_input()
        local third = freya.run.take_input()
        local fourth = freya.run.take_input()
        return {
            first = first,
            second = second,
            third = third,
            fourth_is_nil = fourth == nil,
        }
        "#,
        "@test/run/take-order",
        context.clone(),
    )));
    assert_eq!(
        value.get("first"),
        Some(&HostValue::String("focus on tests".to_owned()))
    );
    assert_eq!(value.get("second"), Some(&HostValue::Integer(2)));
    assert_eq!(value.get("third"), Some(&third));
    assert_eq!(value.get("fourth_is_nil"), Some(&HostValue::Bool(true)));

    let contexts = dispatcher.contexts();
    assert_eq!(
        contexts,
        vec![RecordedTake::from_context(&context); 4],
        "every take_input call must carry the Rust-owned caller identity"
    );
    realm.shutdown();
}

#[test]
fn take_input_rejects_missing_identities_and_cancellation_without_dispatch() {
    let dispatcher = Arc::new(QueueDispatcher::new([HostValue::String(
        "unused".to_owned(),
    )]));
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());

    let missing_run = CallContext::new()
        .with_app("run.app")
        .with_instance("run.instance")
        .with_plugin("run.plugin");
    let missing_instance = CallContext::new()
        .with_app("run.app")
        .with_run("run.identity.1")
        .with_plugin("run.plugin");
    let missing_plugin = CallContext::new()
        .with_app("run.app")
        .with_instance("run.instance")
        .with_run("run.identity.1");
    for (label, context) in [
        ("missing run", missing_run),
        ("missing instance", missing_instance),
        ("missing plugin", missing_plugin),
        ("empty context", CallContext::new()),
    ] {
        let error = expect_err(block_on(realm.eval(
            "return freya.run.take_input()",
            "@test/run/take-invalid",
            context,
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::RunInputRejected,
            "{label}: {error}"
        );
    }

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled = full_context().with_cancellation(cancellation);
    let error = expect_err(block_on(realm.eval(
        "return freya.run.take_input()",
        "@test/run/take-cancelled",
        cancelled,
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(
        dispatcher.contexts().is_empty(),
        "invalid or cancelled contexts must never reach the host dispatcher"
    );
    realm.shutdown();
}

#[test]
fn the_default_host_capability_reports_run_input_unavailable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "return freya.run.take_input()",
        "@test/run/unavailable",
        full_context(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::HostUnavailable);
    realm.shutdown();
}

#[test]
fn host_failures_and_cancellation_after_dispatch_keep_their_codes() {
    let failing = Arc::new(FailingDispatcher {
        code: LuaHostErrorCode::HostFailed,
        message: "the bounded run input queue failed",
    });
    let host = LuaHost::new(failing);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "return freya.run.take_input()",
        "@test/run/host-failure",
        full_context(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::HostFailed);
    assert!(error.message().contains("bounded run input queue failed"));
    realm.shutdown();

    let cancellation = Cancellation::new();
    let dispatcher = Arc::new(QueueDispatcher::cancelling_on_take(
        HostValue::String("late".to_owned()),
        cancellation.clone(),
    ));
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "return freya.run.take_input()",
        "@test/run/cancelled-after-dispatch",
        full_context().with_cancellation(cancellation),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert_eq!(dispatcher.contexts().len(), 1);
    realm.shutdown();
}

#[test]
fn returned_run_input_is_bounded_by_realm_value_limits() {
    let limits = RealmLimits {
        value_limits: ValueLimits::new(2, 2, 4),
        ..RealmLimits::default()
    };
    let dispatcher = Arc::new(QueueDispatcher::new([
        HostValue::String("12345".to_owned()),
        HostValue::Float(f64::NAN),
    ]));
    let host = expect_ok(LuaHost::with_limits(dispatcher, limits));
    let realm = expect_ok(host.start_realm());

    let oversized = expect_err(block_on(realm.eval(
        "return freya.run.take_input()",
        "@test/run/limits-string",
        full_context(),
    )));
    assert_eq!(oversized.code(), LuaHostErrorCode::ValueLimitExceeded);

    let non_finite = expect_err(block_on(realm.eval(
        "return freya.run.take_input()",
        "@test/run/limits-float",
        full_context(),
    )));
    assert_eq!(non_finite.code(), LuaHostErrorCode::ValueInvalid);
    realm.shutdown();

    let long_run_context = CallContext::new()
        .with_app("run.app")
        .with_instance("run.instance")
        .with_run("run.identity.too.long")
        .with_plugin("run.plugin");
    let dispatcher = Arc::new(QueueDispatcher::new([]));
    let host = expect_ok(LuaHost::with_limits(dispatcher, limits));
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "return freya.run.id()",
        "@test/run/limits-id",
        long_run_context,
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    realm.shutdown();
}

#[test]
fn freya_run_is_immutable_and_has_only_identity_and_take_input() {
    let dispatcher = Arc::new(QueueDispatcher::new([]));
    let host = LuaHost::new(dispatcher);
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        local id_assignment = pcall(function()
            freya.run.id = function() return "forged" end
        end)
        local take_assignment = pcall(function()
            freya.run.take_input = function() return "forged" end
        end)
        local module_assignment = pcall(function()
            freya.run = { id = function() return "forged" end }
        end)
        local ok_arg, arg_value = pcall(function()
            return freya.run.id("run.forged")
        end)
        return {
            id = freya.run.id(),
            id_type = type(freya.run.id),
            take_type = type(freya.run.take_input),
            events = type(freya.run.events),
            id_assignment = id_assignment,
            take_assignment = take_assignment,
            module_assignment = module_assignment,
            arg_value = arg_value,
            metatable = getmetatable(freya.run),
        }
        "#,
        "@test/run/immutable",
        full_context(),
    )));
    assert_eq!(
        value.get("id"),
        Some(&HostValue::String("run.identity.1".to_owned()))
    );
    assert_eq!(
        value.get("id_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(
        value.get("take_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(
        value.get("events"),
        Some(&HostValue::String("nil".to_owned()))
    );
    for field in ["id_assignment", "take_assignment", "module_assignment"] {
        assert_eq!(
            value.get(field),
            Some(&HostValue::Bool(false)),
            "{field} must fail"
        );
    }
    assert_ne!(
        value.get("arg_value"),
        Some(&HostValue::String("run.forged".to_owned()))
    );
    assert_eq!(
        value.get("metatable"),
        Some(&HostValue::String("freya.run".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn both_trust_modes_expose_the_run_module() {
    for trust_mode in [RealmTrustMode::AppManaged, RealmTrustMode::HostTrusted] {
        let dispatcher = Arc::new(QueueDispatcher::new([HostValue::map([(
            "text".to_owned(),
            HostValue::String("steer".to_owned()),
        )])]));
        let host = expect_ok(LuaHost::with_trust_mode(dispatcher.clone(), trust_mode));
        let realm = expect_ok(host.start_realm());
        let value = expect_ok(block_on(realm.eval(
            r#"
            local input = freya.run.take_input()
            return { id = freya.run.id(), input = input }
            "#,
            "@test/run/trust-modes",
            full_context(),
        )));
        assert_eq!(
            value.get("id"),
            Some(&HostValue::String("run.identity.1".to_owned())),
            "unexpected run id in {trust_mode:?}"
        );
        assert_eq!(
            value.get("input"),
            Some(&HostValue::map([(
                "text".to_owned(),
                HostValue::String("steer".to_owned())
            )])),
            "unexpected run input in {trust_mode:?}"
        );
        assert_eq!(dispatcher.contexts().len(), 1);
        realm.shutdown();
    }
}
