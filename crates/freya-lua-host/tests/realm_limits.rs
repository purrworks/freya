//! Realm resource limits fail with stable codes without taking down another realm.

mod common;

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use freya_lua_host::{
    CallContext, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue, LuaHost, LuaHostError,
    LuaHostErrorCode, RealmLimits,
};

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
        ..RealmLimits::default()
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
fn a_coroutine_cannot_bypass_the_instruction_hook_or_wedge_the_realm() {
    let host = host_with(RealmLimits::default());
    let realm = expect_ok(host.start_realm());

    let (finished, finished_rx) = std::sync::mpsc::channel();
    let worker_realm = realm.clone();
    let worker = std::thread::spawn(move || {
        let result = block_on(worker_realm.eval(
            "local co = coroutine.create(function() while true do end end); coroutine.resume(co)",
            "@test/coroutine",
            CallContext::new(),
        ));
        let _sent = finished.send(result);
    });
    let result = match finished_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(result) => result,
        Err(_) => panic!("the coroutine chunk did not fail within the hard timeout"),
    };
    let _joined = worker.join();
    let error = expect_err(result);
    assert_eq!(error.code(), LuaHostErrorCode::CallbackFailed);
    assert!(
        error.message().contains("coroutine"),
        "the coroutine error did not name the missing library: {}",
        error.message()
    );

    let value = expect_ok(block_on(realm.eval(
        "return table.concat({ 'still', 'alive' }, '-')",
        "@test/after-coroutine",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::String("still-alive".to_owned()));
    realm.shutdown();

    let other = expect_ok(host.start_realm());
    let value = expect_ok(block_on(other.eval(
        "return 11",
        "@test/other-realm",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(11));
    other.shutdown();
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

struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    entered: bool,
    released: bool,
}

impl Gate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            changed: Condvar::new(),
        }
    }

    fn enter_and_wait(&self) {
        let mut state = lock_gate(&self.state);
        state.entered = true;
        self.changed.notify_all();
        while !state.released {
            state = match self.changed.wait(state) {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }

    fn wait_until_entered(&self) -> bool {
        let mut state = lock_gate(&self.state);
        loop {
            if state.entered {
                return true;
            }
            let (next, timeout) = match self.changed.wait_timeout(state, Duration::from_secs(5)) {
                Ok(result) => result,
                Err(poisoned) => poisoned.into_inner(),
            };
            state = next;
            if timeout.timed_out() {
                return state.entered;
            }
        }
    }

    fn release(&self) {
        let mut state = lock_gate(&self.state);
        state.released = true;
        self.changed.notify_all();
    }
}

fn lock_gate<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

struct GatedDispatcher {
    gate: Arc<Gate>,
}

impl HostDispatcher for GatedDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the gated test dispatcher has no model provider",
        ))
    }

    fn invoke_tool(
        &self,
        _name: &str,
        _arguments: &HostValue,
        _context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        self.gate.enter_and_wait();
        Ok(HostValue::Null)
    }
}

#[test]
fn closing_a_realm_with_a_full_command_queue_does_not_block() {
    let gate = Arc::new(Gate::new());
    let dispatcher: Arc<dyn HostDispatcher> = Arc::new(GatedDispatcher {
        gate: Arc::clone(&gate),
    });
    let limits = RealmLimits {
        queue_capacity: 1,
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_limits(dispatcher, limits));
    let realm = expect_ok(host.start_realm());

    let blocked = realm.eval(
        "freya.tools.invoke('gate', {})",
        "@test/gate",
        CallContext::new(),
    );
    assert!(
        gate.wait_until_entered(),
        "the realm never entered the host operation"
    );

    let queued = realm.eval("return 'queued'", "@test/queued", CallContext::new());
    let overflow = expect_err(block_on(realm.eval(
        "return 'overflow'",
        "@test/overflow",
        CallContext::new(),
    )));
    assert_eq!(overflow.code(), LuaHostErrorCode::QueueFull);

    let (closed, close_returned) = std::sync::mpsc::channel();
    let closing = realm.clone();
    let closer = std::thread::spawn(move || {
        closing.close();
        let _sent = closed.send(());
    });
    let returned = close_returned.recv_timeout(Duration::from_secs(2));
    assert!(
        returned.is_ok(),
        "realm close blocked on a full command queue"
    );
    let _joined = closer.join();
    assert!(realm.is_closed());

    gate.release();
    drop(blocked);
    let value = expect_ok(block_on(queued));
    assert_eq!(value, HostValue::String("queued".to_owned()));
    realm.shutdown();
}

#[test]
fn a_memory_limit_terminates_the_realm_and_another_realm_works() {
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 100_000_000,
        ..RealmLimits::default()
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

#[test]
fn app_managed_realms_hide_ambient_library_doors() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    for expression in [
        "return io",
        "return os",
        "return debug",
        "return package",
        "return load",
        "return dofile",
        "return loadfile",
        "return collectgarbage",
        "return coroutine",
    ] {
        let value = expect_ok(block_on(realm.eval(
            expression,
            "@test/library",
            CallContext::new(),
        )));
        assert_eq!(
            value,
            HostValue::Null,
            "expression was reachable: {expression}"
        );
    }
    let require_type = expect_ok(block_on(realm.eval(
        "return type(require)",
        "@test/library-require",
        CallContext::new(),
    )));
    assert_eq!(
        require_type,
        HostValue::String("function".to_owned()),
        "App Managed realms expose the host-provided require"
    );
    realm.shutdown();
}

#[test]
fn app_managed_realms_keep_the_allowed_library_extensions() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(block_on(realm.eval(
        r#"
        return {
            table.concat({ "a", "b" }, "-"),
            string.upper("ab"),
            math.floor(2.9),
            utf8.len("hé"),
        }
        "#,
        "@test/allowed-libraries",
        CallContext::new(),
    )));
    assert_eq!(
        value,
        HostValue::Array(vec![
            HostValue::String("a-b".to_owned()),
            HostValue::String("AB".to_owned()),
            HostValue::Integer(2),
            HostValue::Integer(2),
        ])
    );
    realm.shutdown();
}
