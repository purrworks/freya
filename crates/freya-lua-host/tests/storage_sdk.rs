//! The immutable `freya.storage` Lua SDK over the host storage seam.
//!
//! These tests drive a controlled [`HostDispatcher`] and assert the rules the
//! SDK exists to preserve: the module and both scope tables are immutable,
//! only the closed operations exist, keys/prefixes/values are bounded and
//! raw-byte safe, list options are closed, caller identity always comes from
//! the Rust-owned call context, cancellation is observed before and after the
//! host call, structured host errors propagate, and Lua cannot reach a scope,
//! path, root, namespace or access token.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostStorageEntry,
    HostStorageScope, HostValue, LuaHost, LuaHostError, LuaHostErrorCode, RealmLimits,
    MAX_STORAGE_KEY_BYTES, MAX_STORAGE_LIST_ENTRIES, MAX_STORAGE_PREFIX_BYTES,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedCall {
    scope: HostStorageScope,
    operation: &'static str,
    key: Option<String>,
    value: Option<Vec<u8>>,
    prefix: Option<Option<String>>,
    limit: Option<usize>,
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

struct StorageDispatcher {
    calls: Mutex<Vec<RecordedCall>>,
    cancel_on_get: AtomicBool,
    fail_code: Option<LuaHostErrorCode>,
}

impl StorageDispatcher {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            cancel_on_get: AtomicBool::new(false),
            fail_code: None,
        }
    }

    fn with_failure(code: LuaHostErrorCode) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            cancel_on_get: AtomicBool::new(false),
            fail_code: Some(code),
        }
    }

    fn calls(&self) -> Vec<RecordedCall> {
        lock(&self.calls).clone()
    }

    fn record(&self, context: &CallContext, call: RecordedCall) {
        lock(&self.calls).push(RecordedCall {
            app_id: context.app_id().map(str::to_owned),
            instance_id: context.instance_id().map(str::to_owned),
            plugin_id: context.plugin_id().map(str::to_owned),
            run_id: context.run_id().map(str::to_owned),
            ..call
        });
    }

    fn check_failure(&self) -> Result<(), LuaHostError> {
        match self.fail_code {
            Some(code) => Err(LuaHostError::new(
                code,
                "the host storage operation failed without leaking data",
            )),
            None => Ok(()),
        }
    }
}

impl HostDispatcher for StorageDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the storage dispatcher has no model provider",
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
            "the storage dispatcher has no tools",
        ))
    }

    fn storage_read(
        &self,
        scope: HostStorageScope,
        key: &str,
        context: &CallContext,
    ) -> Result<Option<Vec<u8>>, LuaHostError> {
        self.record(
            context,
            RecordedCall {
                scope,
                operation: "get",
                key: Some(key.to_owned()),
                value: None,
                prefix: None,
                limit: None,
                app_id: None,
                instance_id: None,
                plugin_id: None,
                run_id: None,
            },
        );
        if self.cancel_on_get.load(Ordering::Acquire) {
            context.cancellation().cancel();
        }
        self.check_failure()?;
        Ok((key == "note").then(|| vec![0, 255, 128]))
    }

    fn storage_write(
        &self,
        scope: HostStorageScope,
        key: &str,
        value: &[u8],
        context: &CallContext,
    ) -> Result<(), LuaHostError> {
        self.record(
            context,
            RecordedCall {
                scope,
                operation: "set",
                key: Some(key.to_owned()),
                value: Some(value.to_vec()),
                prefix: None,
                limit: None,
                app_id: None,
                instance_id: None,
                plugin_id: None,
                run_id: None,
            },
        );
        self.check_failure()
    }

    fn storage_delete(
        &self,
        scope: HostStorageScope,
        key: &str,
        context: &CallContext,
    ) -> Result<bool, LuaHostError> {
        self.record(
            context,
            RecordedCall {
                scope,
                operation: "delete",
                key: Some(key.to_owned()),
                value: None,
                prefix: None,
                limit: None,
                app_id: None,
                instance_id: None,
                plugin_id: None,
                run_id: None,
            },
        );
        self.check_failure()?;
        Ok(key == "note")
    }

    fn storage_exists(
        &self,
        scope: HostStorageScope,
        key: &str,
        context: &CallContext,
    ) -> Result<bool, LuaHostError> {
        self.record(
            context,
            RecordedCall {
                scope,
                operation: "exists",
                key: Some(key.to_owned()),
                value: None,
                prefix: None,
                limit: None,
                app_id: None,
                instance_id: None,
                plugin_id: None,
                run_id: None,
            },
        );
        self.check_failure()?;
        Ok(key == "note")
    }

    fn storage_list(
        &self,
        scope: HostStorageScope,
        prefix: Option<&str>,
        limit: usize,
        context: &CallContext,
    ) -> Result<Vec<HostStorageEntry>, LuaHostError> {
        self.record(
            context,
            RecordedCall {
                scope,
                operation: "list",
                key: None,
                value: None,
                prefix: Some(prefix.map(str::to_owned)),
                limit: Some(limit),
                app_id: None,
                instance_id: None,
                plugin_id: None,
                run_id: None,
            },
        );
        self.check_failure()?;
        Ok(vec![
            HostStorageEntry {
                key: "notes/a".to_owned(),
                bytes: 3,
            },
            HostStorageEntry {
                key: "notes/b".to_owned(),
                bytes: 5,
            },
        ])
    }
}

fn storage_context() -> CallContext {
    CallContext::new()
        .with_app("storage.app")
        .with_instance("storage.instance")
        .with_run("storage.run")
        .with_plugin("storage.plugin")
}

fn eval_storage(
    realm: &freya_lua_host::RealmHandle,
    source: &str,
) -> Result<HostValue, LuaHostError> {
    block_on(realm.eval(source, "@test/storage/sdk.lua", storage_context()))
}

#[test]
fn freya_storage_is_immutable_and_absent_defaults_report_host_unavailable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    for source in [
        "freya.storage = {}",
        "freya.storage.app = {}",
        "freya.storage.instance = {}",
        "freya.storage.app.get = function() end",
        "freya.storage.instance.set = function() end",
        "freya.storage.new_scope = {}",
    ] {
        let error = expect_err(eval_storage(&realm, source));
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
    for source in [
        "return type(freya.storage.app.get) == 'function'",
        "return type(freya.storage.app.set) == 'function'",
        "return type(freya.storage.app.delete) == 'function'",
        "return type(freya.storage.app.exists) == 'function'",
        "return type(freya.storage.app.list) == 'function'",
        "return type(freya.storage.instance.get) == 'function'",
        "return type(freya.storage.instance.list) == 'function'",
    ] {
        assert_eq!(
            expect_ok(eval_storage(&realm, source)),
            HostValue::Bool(true),
            "{source}"
        );
    }
    assert_eq!(
        expect_ok(eval_storage(
            &realm,
            "return freya.storage.app.scope == nil and freya.storage.app.path == nil and freya.storage.app.token == nil and freya.storage.instance.root == nil and freya.storage.other == nil"
        )),
        HostValue::Bool(true)
    );
    for source in [
        "freya.storage.app.get('key')",
        "freya.storage.app.set('key', 'value')",
        "freya.storage.app.delete('key')",
        "freya.storage.app.exists('key')",
        "freya.storage.app.list()",
        "freya.storage.instance.get('key')",
    ] {
        let error = expect_err(eval_storage(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::HostUnavailable,
            "`{source}` must report the absent host storage seam"
        );
    }
    realm.shutdown();
}

#[test]
fn storage_operations_forward_scope_raw_bytes_options_and_caller_context() {
    let dispatcher = Arc::new(StorageDispatcher::new());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let value = expect_ok(eval_storage(
        &realm,
        r#"
        local payload = string.char(0, 255, 128)
        local ok = freya.storage.app.set("note", payload)
        local fetched = freya.storage.app.get("note")
        local present = freya.storage.app.exists("note")
        local removed = freya.storage.app.delete("note")
        local missing = freya.storage.instance.get("missing")
        local entries = freya.storage.instance.list({ prefix = "notes/", limit = 2 })
        local all = freya.storage.app.list()
        return {
            ok = ok,
            equal = fetched == payload,
            present = present,
            removed = removed,
            missing = missing == nil,
            first_key = entries[1].key,
            first_bytes = entries[1].bytes,
            second_key = entries[2].key,
            second_bytes = entries[2].bytes,
            count = #entries,
            all_count = #all,
        }
        "#,
    ));
    assert_eq!(value.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("equal"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("present"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("removed"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("missing"), Some(&HostValue::Bool(true)));
    assert_eq!(
        value.get("first_key"),
        Some(&HostValue::String("notes/a".to_owned()))
    );
    assert_eq!(value.get("first_bytes"), Some(&HostValue::Integer(3)));
    assert_eq!(
        value.get("second_key"),
        Some(&HostValue::String("notes/b".to_owned()))
    );
    assert_eq!(value.get("second_bytes"), Some(&HostValue::Integer(5)));
    assert_eq!(value.get("count"), Some(&HostValue::Integer(2)));
    assert_eq!(value.get("all_count"), Some(&HostValue::Integer(2)));

    let calls = dispatcher.calls();
    assert_eq!(calls.len(), 7);
    assert_eq!(
        calls[0],
        RecordedCall {
            scope: HostStorageScope::App,
            operation: "set",
            key: Some("note".to_owned()),
            value: Some(vec![0, 255, 128]),
            prefix: None,
            limit: None,
            app_id: Some("storage.app".to_owned()),
            instance_id: Some("storage.instance".to_owned()),
            plugin_id: Some("storage.plugin".to_owned()),
            run_id: Some("storage.run".to_owned()),
        }
    );
    assert_eq!(
        calls[1],
        RecordedCall {
            scope: HostStorageScope::App,
            operation: "get",
            key: Some("note".to_owned()),
            value: None,
            prefix: None,
            limit: None,
            app_id: Some("storage.app".to_owned()),
            instance_id: Some("storage.instance".to_owned()),
            plugin_id: Some("storage.plugin".to_owned()),
            run_id: Some("storage.run".to_owned()),
        }
    );
    assert_eq!(calls[2].operation, "exists");
    assert_eq!(calls[3].operation, "delete");
    assert_eq!(calls[4].scope, HostStorageScope::Instance);
    assert_eq!(calls[4].operation, "get");
    assert_eq!(calls[4].key.as_deref(), Some("missing"));
    assert_eq!(calls[5].scope, HostStorageScope::Instance);
    assert_eq!(calls[5].operation, "list");
    assert_eq!(calls[5].prefix, Some(Some("notes/".to_owned())));
    assert_eq!(calls[5].limit, Some(2));
    assert_eq!(calls[6].scope, HostStorageScope::App);
    assert_eq!(calls[6].operation, "list");
    assert_eq!(calls[6].prefix, Some(None));
    assert_eq!(calls[6].limit, Some(MAX_STORAGE_LIST_ENTRIES));
    for call in &calls {
        assert_eq!(call.app_id.as_deref(), Some("storage.app"));
        assert_eq!(call.instance_id.as_deref(), Some("storage.instance"));
        assert_eq!(call.plugin_id.as_deref(), Some("storage.plugin"));
        assert_eq!(call.run_id.as_deref(), Some("storage.run"));
    }
    realm.shutdown();
}

#[test]
fn storage_arguments_are_closed_and_bounded_before_dispatch() {
    let dispatcher = Arc::new(StorageDispatcher::new());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let invalid = [
        "freya.storage.app.get()",
        "freya.storage.app.get('a', 'b')",
        "freya.storage.app.get(42)",
        "freya.storage.app.get('')",
        "freya.storage.app.get(string.char(255))",
        "freya.storage.app.delete({})",
        "freya.storage.app.exists()",
        "freya.storage.app.set('key')",
        "freya.storage.app.set('key', 'value', 'extra')",
        "freya.storage.app.set('key', 42)",
        "freya.storage.app.list({}, {})",
        "freya.storage.app.list('prefix')",
        "freya.storage.app.list({ unknown = true })",
        "freya.storage.app.list({ limit = 0 })",
        "freya.storage.app.list({ limit = -1 })",
        "freya.storage.app.list({ limit = 1.5 })",
        "freya.storage.app.list({ prefix = '' })",
        "freya.storage.app.list({ prefix = string.char(255) })",
    ];
    for source in invalid {
        let error = expect_err(eval_storage(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "`{source}` must reject with VALUE_INVALID"
        );
    }

    let oversized = [
        format!(
            "freya.storage.app.get(string.rep('a', {}))",
            MAX_STORAGE_KEY_BYTES + 1
        ),
        format!(
            "freya.storage.app.set(string.rep('a', {}), 'v')",
            MAX_STORAGE_KEY_BYTES + 1
        ),
        format!(
            "freya.storage.app.list({{ prefix = string.rep('a', {}) }})",
            MAX_STORAGE_PREFIX_BYTES + 1
        ),
        format!(
            "freya.storage.app.list({{ limit = {} }})",
            MAX_STORAGE_LIST_ENTRIES + 1
        ),
    ];
    for source in &oversized {
        let error = expect_err(eval_storage(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueLimitExceeded,
            "`{source}` must reject with VALUE_LIMIT_EXCEEDED"
        );
    }
    assert!(
        dispatcher.calls().is_empty(),
        "invalid storage arguments must never reach the host dispatcher"
    );

    let limits = RealmLimits {
        value_limits: freya_lua_host::ValueLimits::new(4, 4, 8),
        ..RealmLimits::default()
    };
    let limited_host = expect_ok(LuaHost::with_limits(dispatcher, limits));
    let limited = expect_ok(limited_host.start_realm());
    let error = expect_err(eval_storage(
        &limited,
        "freya.storage.app.set('key', '123456789')",
    ));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    assert_eq!(
        expect_ok(eval_storage(
            &limited,
            "return freya.storage.app.set('key', '12345678')"
        )),
        HostValue::Bool(true)
    );
    realm.shutdown();
    limited.shutdown();
}

#[test]
fn storage_cancellation_is_observed_before_and_after_the_host_call() {
    let dispatcher = Arc::new(StorageDispatcher::new());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled_context = CallContext::new()
        .with_app("storage.app")
        .with_instance("storage.instance")
        .with_plugin("storage.plugin")
        .with_cancellation(cancellation);
    let error = expect_err(block_on(realm.eval(
        "freya.storage.app.get('key')",
        "@test/storage/cancelled-before",
        cancelled_context,
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(
        dispatcher.calls().is_empty(),
        "a pre-cancelled call must not reach the host dispatcher"
    );

    dispatcher.cancel_on_get.store(true, Ordering::Release);
    let error = expect_err(eval_storage(&realm, "return freya.storage.app.get('note')"));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(error.message().contains("after cancellation"));
    assert_eq!(dispatcher.calls().len(), 1);
    realm.shutdown();
}

#[test]
fn storage_host_errors_propagate_as_structured_codes_without_leaking_data() {
    for code in [
        LuaHostErrorCode::StorageUnavailable,
        LuaHostErrorCode::StorageRejected,
        LuaHostErrorCode::StorageFailed,
    ] {
        let dispatcher = Arc::new(StorageDispatcher::with_failure(code));
        let host: Arc<dyn HostDispatcher> = dispatcher.clone();
        let host = LuaHost::new(host);
        let realm = expect_ok(host.start_realm());
        let error = expect_err(eval_storage(
            &realm,
            "freya.storage.app.set('key', 'secret-value-bytes')",
        ));
        assert_eq!(error.code(), code);
        assert!(!error.message().contains("secret-value-bytes"));
        realm.shutdown();
    }
}
