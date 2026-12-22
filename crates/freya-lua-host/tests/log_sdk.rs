//! `freya.log` SDK and `HostDispatcher::log` seam behavior.

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostLogLevel,
    HostLogRecord, HostValue, LuaHost, LuaHostError, LuaHostErrorCode, PackageSource, RealmLimits,
    RealmTrustMode, ValueLimits,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

#[derive(Clone, Debug, PartialEq)]
struct RecordedLog {
    record: HostLogRecord,
    app_id: Option<String>,
    instance_id: Option<String>,
    run_id: Option<String>,
    plugin_id: Option<String>,
}

#[derive(Default)]
struct RecordingDispatcher {
    logs: Mutex<Vec<RecordedLog>>,
}

impl RecordingDispatcher {
    fn logs(&self) -> Vec<RecordedLog> {
        lock(&self.logs).clone()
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

    fn log(&self, record: &HostLogRecord, context: &CallContext) -> Result<(), LuaHostError> {
        lock(&self.logs).push(RecordedLog {
            record: record.clone(),
            app_id: context.app_id().map(str::to_owned),
            instance_id: context.instance_id().map(str::to_owned),
            run_id: context.run_id().map(str::to_owned),
            plugin_id: context.plugin_id().map(str::to_owned),
        });
        Ok(())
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

    fn log(&self, _record: &HostLogRecord, _context: &CallContext) -> Result<(), LuaHostError> {
        Err(LuaHostError::new(self.code, self.message))
    }
}

struct CancellingDispatcher {
    cancellation: Cancellation,
    calls: AtomicUsize,
}

impl HostDispatcher for CancellingDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the cancelling dispatcher has no model provider",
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
            "the cancelling dispatcher has no tool registry",
        ))
    }

    fn log(&self, _record: &HostLogRecord, _context: &CallContext) -> Result<(), LuaHostError> {
        let _count = self.calls.fetch_add(1, Ordering::SeqCst);
        self.cancellation.cancel();
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[test]
fn log_levels_dispatch_bounded_records_with_caller_context() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new()
        .with_app("log.app")
        .with_instance("log.instance")
        .with_run("log.run")
        .with_plugin("log.plugin");

    let value = expect_ok(block_on(realm.eval(
        r#"
        freya.log.debug("debug message", { count = 2, tags = { "a", "b" }, ok = true })
        freya.log.info("info message")
        freya.log.warn("warn message", {})
        freya.log.error("error message", { nested = { ratio = 1.5 } })
        return true
        "#,
        "@test/log/levels",
        context,
    )));
    assert_eq!(value, HostValue::Bool(true));

    let logs = dispatcher.logs();
    assert_eq!(logs.len(), 4);
    assert_eq!(
        logs.iter().map(|log| log.record.level).collect::<Vec<_>>(),
        vec![
            HostLogLevel::Debug,
            HostLogLevel::Info,
            HostLogLevel::Warn,
            HostLogLevel::Error,
        ]
    );
    assert_eq!(
        [
            HostLogLevel::Debug.as_str(),
            HostLogLevel::Info.as_str(),
            HostLogLevel::Warn.as_str(),
            HostLogLevel::Error.as_str(),
        ],
        ["debug", "info", "warn", "error"]
    );
    assert_eq!(logs[0].record.message, "debug message");
    assert_eq!(
        logs[0].record.fields,
        BTreeMap::from([
            ("count".to_owned(), HostValue::Integer(2)),
            ("ok".to_owned(), HostValue::Bool(true)),
            (
                "tags".to_owned(),
                HostValue::Array(vec![
                    HostValue::String("a".to_owned()),
                    HostValue::String("b".to_owned()),
                ])
            ),
        ])
    );
    assert_eq!(logs[1].record.message, "info message");
    assert!(logs[1].record.fields.is_empty());
    assert_eq!(logs[2].record.message, "warn message");
    assert!(logs[2].record.fields.is_empty());
    assert_eq!(logs[3].record.message, "error message");
    assert_eq!(
        logs[3].record.fields,
        BTreeMap::from([(
            "nested".to_owned(),
            HostValue::map([("ratio".to_owned(), HostValue::Float(1.5))])
        )])
    );
    for log in &logs {
        assert_eq!(log.app_id.as_deref(), Some("log.app"));
        assert_eq!(log.instance_id.as_deref(), Some("log.instance"));
        assert_eq!(log.run_id.as_deref(), Some("log.run"));
        assert_eq!(log.plugin_id.as_deref(), Some("log.plugin"));
    }
    realm.shutdown();
}

#[test]
fn log_identity_comes_only_from_the_rust_context() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new()
        .with_app("real.app")
        .with_instance("real.instance")
        .with_run("real.run")
        .with_plugin("real.plugin");

    let value = expect_ok(block_on(realm.eval(
        r#"
        freya.log.info("spoof", {
            app = "evil.app",
            instance = "evil.instance",
            run = "evil.run",
            plugin = "evil.plugin",
        })
        return true
        "#,
        "@test/log/identity",
        context,
    )));
    assert_eq!(value, HostValue::Bool(true));

    let logs = dispatcher.logs();
    assert_eq!(logs.len(), 1);
    let log = &logs[0];
    assert_eq!(log.app_id.as_deref(), Some("real.app"));
    assert_eq!(log.instance_id.as_deref(), Some("real.instance"));
    assert_eq!(log.run_id.as_deref(), Some("real.run"));
    assert_eq!(log.plugin_id.as_deref(), Some("real.plugin"));
    assert_eq!(
        log.record.fields.get("app"),
        Some(&HostValue::String("evil.app".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn log_during_entry_loading_uses_the_load_context() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new()
        .with_app("load.app")
        .with_plugin("load.plugin");

    let _registrations = expect_ok(block_on(realm.load(
        &PackageSource::inline(
            r#"freya.log.info("loading", { phase = "entry" })"#,
            "@test/log/entry.lua",
        ),
        context,
    )));
    let logs = dispatcher.logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].record.message, "loading");
    assert_eq!(logs[0].app_id.as_deref(), Some("load.app"));
    assert_eq!(logs[0].plugin_id.as_deref(), Some("load.plugin"));
    assert_eq!(logs[0].instance_id, None);
    assert_eq!(logs[0].run_id, None);
    realm.shutdown();
}

#[test]
fn invalid_log_inputs_are_rejected_before_dispatch() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new().with_app("log.app");

    let invalid_cases = [
        r#"freya.log.info(42)"#,
        r#"freya.log.info(string.char(255))"#,
        r#"freya.log.info("x", "fields")"#,
        r#"freya.log.info("x", { "a", "b" })"#,
        r#"freya.log.info("x", { a = 1, [1] = "b" })"#,
        r#"freya.log.info("x", { [2] = "b" })"#,
        r#"local t = {}; t.self = t; freya.log.info("x", t)"#,
        r#"freya.log.info("x", { value = math.huge })"#,
        r#"freya.log.info("x", { value = 0/0 })"#,
        r#"freya.log.info("x", { fn = function() end })"#,
    ];
    for source in invalid_cases {
        let error = expect_err(block_on(realm.eval(
            source,
            "@test/log/invalid",
            context.clone(),
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "source: {source}"
        );
    }
    assert!(
        dispatcher.logs().is_empty(),
        "invalid log records must never reach the host dispatcher"
    );

    let limits = RealmLimits {
        value_limits: ValueLimits::new(2, 2, 8),
        ..RealmLimits::default()
    };
    let limited_host = expect_ok(LuaHost::with_limits(dispatcher.clone(), limits));
    let limited = expect_ok(limited_host.start_realm());
    for source in [
        r#"freya.log.info("123456789")"#,
        r#"freya.log.info("ok", { text = "123456789" })"#,
        r#"freya.log.info("ok", { a = 1, b = 2, c = 3 })"#,
        r#"freya.log.info("ok", { a = { b = { c = 1 } } })"#,
    ] {
        let error = expect_err(block_on(limited.eval(
            source,
            "@test/log/limited",
            context.clone(),
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueLimitExceeded,
            "source: {source}"
        );
    }
    let accepted = expect_ok(block_on(limited.eval(
        r#"freya.log.info("12345678", { a = "12345678", b = 2 }) return true"#,
        "@test/log/limited-accepted",
        context,
    )));
    assert_eq!(accepted, HostValue::Bool(true));
    realm.shutdown();
    limited.shutdown();
}

#[test]
fn the_default_host_capability_reports_logging_unavailable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        r#"freya.log.info("hello")"#,
        "@test/log/unavailable",
        CallContext::new().with_app("log.app"),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::HostUnavailable);
    realm.shutdown();
}

#[test]
fn host_log_failures_propagate_as_structured_errors() {
    let dispatcher = Arc::new(FailingDispatcher {
        code: LuaHostErrorCode::QueueFull,
        message: "the bounded log sink is full",
    });
    let host = LuaHost::new(dispatcher);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        r#"freya.log.warn("hello", { count = 1 })"#,
        "@test/log/full",
        CallContext::new().with_app("log.app"),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::QueueFull);
    assert!(error.message().contains("bounded log sink is full"));
    realm.shutdown();
}

#[test]
fn cancelled_log_calls_do_not_reach_the_host_dispatcher() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let context = CallContext::new()
        .with_app("log.app")
        .with_cancellation(cancellation);
    let error = expect_err(block_on(realm.eval(
        r#"freya.log.error("hello")"#,
        "@test/log/cancelled",
        context,
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(dispatcher.logs().is_empty());
    realm.shutdown();
}

#[test]
fn log_calls_cancelled_after_dispatch_are_rejected() {
    let cancellation = Cancellation::new();
    let dispatcher = Arc::new(CancellingDispatcher {
        cancellation: cancellation.clone(),
        calls: AtomicUsize::new(0),
    });
    let host = LuaHost::new(dispatcher.clone());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new()
        .with_app("log.app")
        .with_cancellation(cancellation);
    let error = expect_err(block_on(realm.eval(
        r#"freya.log.info("hello")"#,
        "@test/log/cancel-after",
        context,
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert_eq!(
        dispatcher.calls.load(Ordering::SeqCst),
        1,
        "the record reached the host before the post-dispatch cancellation check"
    );
    realm.shutdown();
}

#[test]
fn freya_log_is_immutable_and_has_only_closed_levels() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host = LuaHost::new(dispatcher);
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        local assignment_rejected = pcall(function()
            freya.log.info = function() end
        end)
        local module_rejected = pcall(function()
            freya.log = {}
        end)
        return {
            debug = type(freya.log.debug),
            info = type(freya.log.info),
            warn = type(freya.log.warn),
            error = type(freya.log.error),
            trace = type(freya.log.trace),
            level_assignment_rejected = assignment_rejected,
            module_assignment_rejected = module_rejected,
        }
        "#,
        "@test/log/immutable",
        CallContext::new(),
    )));
    for name in ["debug", "info", "warn", "error"] {
        assert_eq!(
            value.get(name),
            Some(&HostValue::String("function".to_owned())),
            "missing log level `{name}`"
        );
    }
    assert_eq!(
        value.get("trace"),
        Some(&HostValue::String("nil".to_owned()))
    );
    assert_eq!(
        value.get("level_assignment_rejected"),
        Some(&HostValue::Bool(false))
    );
    assert_eq!(
        value.get("module_assignment_rejected"),
        Some(&HostValue::Bool(false))
    );
    realm.shutdown();
}

#[test]
fn both_trust_modes_expose_the_log_and_json_modules() {
    for trust_mode in [RealmTrustMode::AppManaged, RealmTrustMode::HostTrusted] {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let host = expect_ok(LuaHost::with_trust_mode(dispatcher.clone(), trust_mode));
        let realm = expect_ok(host.start_realm());
        assert_eq!(realm.trust_mode(), trust_mode);
        let context = CallContext::new().with_app("trust.app");
        let value = expect_ok(block_on(realm.eval(
            r#"
            freya.log.info("trusted", { mode = "both" })
            return freya.json.encode(freya.json.decode([[{"ok":true}]]))
            "#,
            "@test/log/trust-modes",
            context,
        )));
        assert_eq!(
            value,
            HostValue::String("{\"ok\":true}".to_owned()),
            "unexpected JSON result in {trust_mode:?}"
        );
        let logs = dispatcher.logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].record.message, "trusted");
        assert_eq!(
            logs[0].record.fields.get("mode"),
            Some(&HostValue::String("both".to_owned()))
        );
        assert_eq!(logs[0].app_id.as_deref(), Some("trust.app"));
        realm.shutdown();
    }
}
