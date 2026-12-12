//! Realm resource limits fail with stable codes without taking down another realm.

mod common;

use freya_lua_host::{CallContext, LuaHost, RealmLimits, RealmLimits as Limits};
use freya_lua_host::{HostValue, LuaHostErrorCode};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

fn host_with(limits: RealmLimits) -> LuaHost {
    expect_ok(LuaHost::with_limits(test_dispatcher(), limits))
}

fn small_limits() -> RealmLimits {
    RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 20_000,
        instruction_check_interval: 200,
        queue_capacity: 8,
        ..Limits::default()
    }
}

#[test]
fn a_realm_evaluates_a_chunk_in_its_owner_thread() {
    let host = host_with(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        "return { answer = 40 + 2 }",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(value.get("answer").and_then(HostValue::as_i64), Some(42));
    realm.shutdown();
    assert!(realm.is_closed());
}

#[test]
fn a_lua_runtime_error_is_structured_and_the_realm_stays_available() {
    let host = host_with(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "error('boom')",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::CallbackFailed);
    assert!(error.message().contains("boom"));
    let value = expect_ok(block_on(realm.eval(
        "return 'still alive'",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::String("still alive".to_owned()));
    realm.shutdown();
}

#[test]
fn a_cyclic_table_is_rejected() {
    let host = host_with(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "local t = {}; t.self = t; return t",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);
    realm.shutdown();
}

#[test]
fn a_function_cannot_cross_the_value_boundary() {
    let host = host_with(RealmLimits::default());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "return function() end",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);
    realm.shutdown();
}

#[test]
fn an_instruction_limit_terminates_the_realm_and_another_realm_works() {
    let host = host_with(small_limits());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "while true do end",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::InstructionLimit);
    assert!(realm.is_failed());
    let late = expect_err(block_on(realm.eval(
        "return 1",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(late.code(), LuaHostErrorCode::RealmFailed);
    realm.shutdown();

    let other = expect_ok(host.start_realm());
    let value = expect_ok(block_on(other.eval(
        "return 7",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(7));
    other.shutdown();
}

#[test]
fn a_memory_limit_terminates_the_realm_and_another_realm_works() {
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 100_000_000,
        ..Limits::default()
    };
    let host = host_with(limits);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "local t = {}; for i = 1, 1000000 do t[i] = { i } end; return #t",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::MemoryLimit);
    assert!(realm.is_failed());
    realm.shutdown();

    let other = expect_ok(host.start_realm());
    let value = expect_ok(block_on(other.eval(
        "return 9",
        "@test/chunk",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(9));
    other.shutdown();
}
