//! Whole-value conversion budgets, shared-reference expansion and rejection
//! across the eval, JSON, callback and tool-argument paths.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use freya_lua_host::{
    CallContext, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue, LuaHost, LuaHostError,
    LuaHostErrorCode, PackageSource,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

const LARGE_SHARED_STRING_TABLE: &str = r#"
local shared = string.rep('a', 1048576)
local values = {}
for index = 1, 4096 do
    values[index] = shared
end
return values
"#;

const SHARED_BINARY_DAG: &str = r#"
local node = { leaf = 1 }
for _ = 1, 15 do
    node = { a = node, b = node }
end
return node
"#;

const SHARED_BINARY_DAG_CALLBACK_ENTRY: &str = r#"
local node = { leaf = 1 }
for _ = 1, 15 do
    node = { a = node, b = node }
end
freya.app.command("budget.dag", function()
    return node
end)
"#;

#[derive(Default)]
struct RecordingDispatcher {
    tool_calls: AtomicUsize,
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
        let _previous = self.tool_calls.fetch_add(1, Ordering::AcqRel);
        Ok(HostValue::Null)
    }
}

#[test]
fn repeated_large_shared_strings_fail_with_a_total_budget_error() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        LARGE_SHARED_STRING_TABLE,
        "@test/value-budget/shared-strings",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    assert!(
        error.message().contains("total budget"),
        "the total string budget reason was lost: {}",
        error.message()
    );
    let alive = expect_ok(block_on(realm.eval(
        "return 'still alive'",
        "@test/value-budget/alive",
        CallContext::new(),
    )));
    assert_eq!(alive, HostValue::String("still alive".to_owned()));
    realm.shutdown();
}

#[test]
fn a_shared_binary_dag_is_rejected_quickly_by_the_total_value_budget() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let started = Instant::now();
    let error = expect_err(block_on(realm.eval(
        SHARED_BINARY_DAG,
        "@test/value-budget/shared-dag",
        CallContext::new(),
    )));
    let elapsed = started.elapsed();
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    assert!(
        error.message().contains("total budget"),
        "the total value budget reason was lost: {}",
        error.message()
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the shared binary DAG rejection took too long: {elapsed:?}"
    );
    let alive = expect_ok(block_on(realm.eval(
        "return 'still alive'",
        "@test/value-budget/alive",
        CallContext::new(),
    )));
    assert_eq!(alive, HostValue::String("still alive".to_owned()));
    realm.shutdown();
}

#[test]
fn normal_small_shared_values_still_convert() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        local shared = { text = 'shared' }
        local text = 'repeat'
        return { first = shared, second = shared, texts = { text, text } }
        "#,
        "@test/value-budget/small-shared",
        CallContext::new(),
    )));
    let shared = HostValue::map([("text".to_owned(), HostValue::String("shared".to_owned()))]);
    assert_eq!(value.get("first"), Some(&shared));
    assert_eq!(value.get("second"), Some(&shared));
    assert_eq!(
        value.get("texts"),
        Some(&HostValue::Array(vec![
            HostValue::String("repeat".to_owned()),
            HostValue::String("repeat".to_owned()),
        ]))
    );
    realm.shutdown();
}

#[test]
fn json_encode_rejects_shared_reference_expansion_over_the_value_budget() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let dag_error = expect_err(block_on(realm.eval(
        r#"
        local node = { leaf = 1 }
        for _ = 1, 15 do
            node = { a = node, b = node }
        end
        return freya.json.encode(node)
        "#,
        "@test/value-budget/json-dag",
        CallContext::new(),
    )));
    assert_eq!(dag_error.code(), LuaHostErrorCode::ValueLimitExceeded);
    assert!(
        dag_error.message().contains("total budget"),
        "the JSON encode total budget reason was lost: {}",
        dag_error.message()
    );

    let string_error = expect_err(block_on(realm.eval(
        r#"
        local shared = string.rep('a', 1048576)
        local values = {}
        for index = 1, 4096 do
            values[index] = shared
        end
        return freya.json.encode(values)
        "#,
        "@test/value-budget/json-strings",
        CallContext::new(),
    )));
    assert_eq!(string_error.code(), LuaHostErrorCode::ValueLimitExceeded);
    assert!(
        string_error.message().contains("total budget"),
        "the JSON encode total string reason was lost: {}",
        string_error.message()
    );
    realm.shutdown();
}

#[test]
fn callback_returns_and_tool_arguments_share_the_conversion_budget() {
    let concrete = Arc::new(RecordingDispatcher::default());
    let dispatcher: Arc<dyn HostDispatcher> = concrete.clone();
    let host = LuaHost::new(dispatcher);
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(block_on(realm.load(
        &PackageSource::inline(
            SHARED_BINARY_DAG_CALLBACK_ENTRY,
            "@test/value-budget/callback.lua",
        ),
        CallContext::new(),
    )));
    assert_eq!(registrations.commands.len(), 1);

    let callback_error = expect_err(block_on(realm.call_callback(
        registrations.commands[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(callback_error.code(), LuaHostErrorCode::ValueLimitExceeded);
    assert!(
        callback_error.message().contains("total budget"),
        "the callback total budget reason was lost: {}",
        callback_error.message()
    );

    let tool_error = expect_err(block_on(realm.eval(
        r#"
        local node = { leaf = 1 }
        for _ = 1, 15 do
            node = { a = node, b = node }
        end
        return freya.tools.invoke("budget.tool", node)
        "#,
        "@test/value-budget/tool-arguments",
        CallContext::new(),
    )));
    assert_eq!(tool_error.code(), LuaHostErrorCode::ValueLimitExceeded);
    assert!(
        tool_error.message().contains("total budget"),
        "the tool argument total budget reason was lost: {}",
        tool_error.message()
    );
    assert_eq!(
        concrete.tool_calls.load(Ordering::Acquire),
        0,
        "the host tool dispatcher must not be called for rejected argument data"
    );
    realm.shutdown();
}
