//! The immutable `freya.network` Lua SDK over the host network seam.
//!
//! These tests drive a controlled [`HostDispatcher`] and assert the rules the
//! SDK exists to preserve: the module is immutable, only the closed bounded
//! `request` operation exists, host/payload/timeout options are validated and
//! bounded before dispatch, caller identity always comes from the Rust-owned
//! call context, cancellation is observed before and after the host call,
//! structured host errors propagate, and Lua cannot reach a grant, access
//! token, scheme, port, path, transport or endpoint.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use freya_lua_host::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostNetworkRequest,
    HostValue, LuaHost, LuaHostError, LuaHostErrorCode, RealmLimits, ValueLimits,
    MAX_NETWORK_HOST_BYTES, MAX_NETWORK_PAYLOAD_BYTES, MAX_NETWORK_RESPONSE_BYTES,
    MAX_NETWORK_TIMEOUT_MS,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedCall {
    host: String,
    payload: Vec<u8>,
    timeout: Option<Duration>,
    app_id: Option<String>,
    instance_id: Option<String>,
    plugin_id: Option<String>,
    run_id: Option<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

struct NetworkDispatcher {
    calls: Mutex<Vec<RecordedCall>>,
    cancel_on_request: AtomicBool,
    fail_code: Option<LuaHostErrorCode>,
    oversized_response: AtomicBool,
}

impl NetworkDispatcher {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            cancel_on_request: AtomicBool::new(false),
            fail_code: None,
            oversized_response: AtomicBool::new(false),
        }
    }

    fn with_failure(code: LuaHostErrorCode) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            cancel_on_request: AtomicBool::new(false),
            fail_code: Some(code),
            oversized_response: AtomicBool::new(false),
        }
    }

    fn calls(&self) -> Vec<RecordedCall> {
        lock(&self.calls).clone()
    }
}

impl HostDispatcher for NetworkDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the network dispatcher has no model provider",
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
            "the network dispatcher has no tools",
        ))
    }

    fn network_request(
        &self,
        request: HostNetworkRequest,
        context: &CallContext,
    ) -> Result<Vec<u8>, LuaHostError> {
        lock(&self.calls).push(RecordedCall {
            host: request.host.clone(),
            payload: request.payload.clone(),
            timeout: request.timeout,
            app_id: context.app_id().map(str::to_owned),
            instance_id: context.instance_id().map(str::to_owned),
            plugin_id: context.plugin_id().map(str::to_owned),
            run_id: context.run_id().map(str::to_owned),
        });
        if self.cancel_on_request.load(Ordering::Acquire) {
            context.cancellation().cancel();
        }
        if let Some(code) = self.fail_code {
            return Err(LuaHostError::new(
                code,
                "the host network operation failed without leaking payload bytes",
            ));
        }
        if self.oversized_response.load(Ordering::Acquire) {
            return Ok(vec![b'x'; MAX_NETWORK_RESPONSE_BYTES + 1]);
        }
        let _ = context;
        Ok(vec![b'r', 0, 255, b'k'])
    }
}

fn network_context() -> CallContext {
    CallContext::new()
        .with_app("network.app")
        .with_instance("network.instance")
        .with_run("network.run")
        .with_plugin("network.plugin")
}

fn eval_network(
    realm: &freya_lua_host::RealmHandle,
    source: &str,
) -> Result<HostValue, LuaHostError> {
    block_on(realm.eval(source, "@test/network/sdk.lua", network_context()))
}

#[test]
fn freya_network_is_immutable_and_absent_default_reports_host_unavailable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    for source in [
        "freya.network = {}",
        "freya.network.request = function() end",
        "freya.network.host = 'api.example.com'",
        "freya.network.token = 'token'",
    ] {
        let error = expect_err(eval_network(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "`{source}` must be read-only"
        );
        assert!(
            error.message().contains("read-only"),
            "`{source}` must explain immutability: {}",
            error.message()
        );
    }
    assert_eq!(
        expect_ok(eval_network(
            &realm,
            "return type(freya.network.request) == 'function'"
        )),
        HostValue::Bool(true)
    );
    assert_eq!(
        expect_ok(eval_network(
            &realm,
            "return freya.network.host == nil and freya.network.token == nil and freya.network.transport == nil and freya.network.timeout == nil"
        )),
        HostValue::Bool(true)
    );
    let error = expect_err(eval_network(
        &realm,
        "return freya.network.request({ host = 'api.example.com', payload = 'hello' })",
    ));
    assert_eq!(error.code(), LuaHostErrorCode::HostUnavailable);
    realm.shutdown();
}

#[test]
fn network_request_forwards_closed_options_binary_payload_timeout_and_context() {
    let dispatcher = Arc::new(NetworkDispatcher::new());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let value = expect_ok(eval_network(
        &realm,
        r#"
        local payload = string.char(0, 255, 128) .. "body"
        local response = freya.network.request({
            host = "api.example.com",
            payload = payload,
            timeout_ms = 1500,
        })
        local default_timeout = freya.network.request({
            host = "cdn.example.com",
            payload = "",
        })
        return {
            response_equal = response == string.char(114, 0, 255, 107),
            default_equal = default_timeout == string.char(114, 0, 255, 107),
        }
        "#,
    ));
    assert_eq!(value.get("response_equal"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("default_equal"), Some(&HostValue::Bool(true)));

    let calls = dispatcher.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0],
        RecordedCall {
            host: "api.example.com".to_owned(),
            payload: vec![0, 255, 128, b'b', b'o', b'd', b'y'],
            timeout: Some(Duration::from_millis(1500)),
            app_id: Some("network.app".to_owned()),
            instance_id: Some("network.instance".to_owned()),
            plugin_id: Some("network.plugin".to_owned()),
            run_id: Some("network.run".to_owned()),
        }
    );
    assert_eq!(calls[1].host, "cdn.example.com");
    assert_eq!(calls[1].payload, Vec::<u8>::new());
    assert_eq!(calls[1].timeout, None);
    for call in &calls {
        assert_eq!(call.app_id.as_deref(), Some("network.app"));
        assert_eq!(call.instance_id.as_deref(), Some("network.instance"));
        assert_eq!(call.plugin_id.as_deref(), Some("network.plugin"));
        assert_eq!(call.run_id.as_deref(), Some("network.run"));
    }
    realm.shutdown();
}

#[test]
fn network_arguments_are_closed_and_bounded_before_dispatch() {
    let dispatcher = Arc::new(NetworkDispatcher::new());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let invalid = [
        "freya.network.request()",
        "freya.network.request({ host = 'api.example.com', payload = 'x' }, {})",
        "freya.network.request('api.example.com')",
        "freya.network.request({})",
        "freya.network.request({ host = 'api.example.com' })",
        "freya.network.request({ payload = 'x' })",
        "freya.network.request({ host = 'api.example.com', payload = 'x', unknown = true })",
        "freya.network.request({ host = 42, payload = 'x' })",
        "freya.network.request({ host = 'api.example.com', payload = 42 })",
        "freya.network.request({ host = 'api.example.com', payload = 'x', timeout_ms = 0 })",
        "freya.network.request({ host = 'api.example.com', payload = 'x', timeout_ms = -1 })",
        "freya.network.request({ host = 'api.example.com', payload = 'x', timeout_ms = 1.5 })",
        "freya.network.request({ host = 'api.example.com', payload = 'x', timeout_ms = '5' })",
        "freya.network.request({ host = '', payload = 'x' })",
        "freya.network.request({ host = 'API.example.com', payload = 'x' })",
        "freya.network.request({ host = 'https://api.example.com', payload = 'x' })",
        "freya.network.request({ host = 'api.example.com:443', payload = 'x' })",
        "freya.network.request({ host = 'api.example.com/path', payload = 'x' })",
        "freya.network.request({ host = '*.example.com', payload = 'x' })",
        "freya.network.request({ host = '-api.example.com', payload = 'x' })",
        "freya.network.request({ host = string.char(255), payload = 'x' })",
    ];
    for source in invalid {
        let error = expect_err(eval_network(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "`{source}` must reject with VALUE_INVALID"
        );
    }

    let oversized = [
        format!(
            "freya.network.request({{ host = string.rep('a', {}), payload = 'x' }})",
            MAX_NETWORK_HOST_BYTES + 1
        ),
        format!(
            "freya.network.request({{ host = 'api.example.com', payload = string.rep('a', {}) }})",
            MAX_NETWORK_PAYLOAD_BYTES + 1
        ),
        format!(
            "freya.network.request({{ host = 'api.example.com', payload = 'x', timeout_ms = {} }})",
            MAX_NETWORK_TIMEOUT_MS + 1
        ),
    ];
    for source in &oversized {
        let error = expect_err(eval_network(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueLimitExceeded,
            "`{source}` must reject with VALUE_LIMIT_EXCEEDED"
        );
    }
    assert!(
        dispatcher.calls().is_empty(),
        "invalid network arguments must never reach the host dispatcher"
    );

    let limits = RealmLimits {
        value_limits: ValueLimits::new(4, 4, 8),
        ..RealmLimits::default()
    };
    let limited_host = expect_ok(LuaHost::with_limits(dispatcher.clone(), limits));
    let limited = expect_ok(limited_host.start_realm());
    let error = expect_err(eval_network(
        &limited,
        "freya.network.request({ host = 'api.example.com', payload = '123456789' })",
    ));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    assert_eq!(
        expect_ok(eval_network(
            &limited,
            "return freya.network.request({ host = 'api.example.com', payload = '12345678' }) ~= nil"
        )),
        HostValue::Bool(true)
    );
    assert_eq!(dispatcher.calls().len(), 1);
    realm.shutdown();
    limited.shutdown();
}

#[test]
fn network_cancellation_is_observed_before_and_after_the_host_call() {
    let dispatcher = Arc::new(NetworkDispatcher::new());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled_context = network_context().with_cancellation(cancellation);
    let error = expect_err(block_on(realm.eval(
        "freya.network.request({ host = 'api.example.com', payload = 'x' })",
        "@test/network/cancelled-before",
        cancelled_context,
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(
        dispatcher.calls().is_empty(),
        "a pre-cancelled call must not reach the host dispatcher"
    );

    dispatcher.cancel_on_request.store(true, Ordering::Release);
    let error = expect_err(eval_network(
        &realm,
        "return freya.network.request({ host = 'api.example.com', payload = 'x' })",
    ));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(error.message().contains("after cancellation"));
    assert_eq!(dispatcher.calls().len(), 1);
    realm.shutdown();
}

#[test]
fn network_host_errors_propagate_as_structured_codes_without_leaking_payload() {
    for code in [
        LuaHostErrorCode::NetworkUnavailable,
        LuaHostErrorCode::NetworkRejected,
        LuaHostErrorCode::NetworkFailed,
    ] {
        let dispatcher = Arc::new(NetworkDispatcher::with_failure(code));
        let host: Arc<dyn HostDispatcher> = dispatcher.clone();
        let host = LuaHost::new(host);
        let realm = expect_ok(host.start_realm());
        let error = expect_err(eval_network(
            &realm,
            "return freya.network.request({ host = 'api.example.com', payload = 'secret-payload-bytes' })",
        ));
        assert_eq!(error.code(), code);
        assert!(!error.message().contains("secret-payload-bytes"));
        realm.shutdown();
    }
}

#[test]
fn network_response_bound_is_enforced_before_returning_to_lua() {
    let dispatcher = Arc::new(NetworkDispatcher::new());
    dispatcher.oversized_response.store(true, Ordering::Release);
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(eval_network(
        &realm,
        "return freya.network.request({ host = 'api.example.com', payload = 'x' })",
    ));
    assert_eq!(error.code(), LuaHostErrorCode::NetworkRejected);
    assert!(error.message().contains("byte limit"));
    assert_eq!(dispatcher.calls().len(), 1);
    realm.shutdown();
}
