//! Realm resource limits fail with stable codes without taking down another realm.

mod common;

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use freya_lua_host::{
    CallContext, HostContinuation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue,
    LuaHost, LuaHostError, LuaHostErrorCode, PackageSource, RealmLimits, ValueLimits,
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

// App Managed realms hide the ambient `coroutine` library, so this test
// proves the hidden-library policy and realm availability. The global Lua
// instruction hook over Lua-created coroutine threads is covered separately by
// the raw-Lua unit test in `freya-lua-host/src/realm.rs` and by the Host
// Trusted `RealmHandle` test in `tests/trust_modes.rs`.
#[test]
fn app_managed_realm_hides_the_ambient_coroutine_library_and_stays_available() {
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
fn a_lua_memory_failure_during_value_conversion_reports_memory_limit() {
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 100_000_000,
        value_limits: ValueLimits {
            max_string_bytes: 4 * 1024 * 1024,
            max_total_string_bytes: 8 * 1024 * 1024,
            ..ValueLimits::default()
        },
        ..RealmLimits::default()
    };
    let host = host_with(limits);
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(block_on(realm.load(
        &PackageSource::inline(
            "freya.app.command('echo', function(arguments) return { size = #arguments } end)",
            "@test/memory-conversion.lua",
        ),
        CallContext::new(),
    )));
    let error = expect_err(block_on(realm.call_callback(
        registrations.commands[0].callback,
        HostValue::String("a".repeat(3 * 1024 * 1024)),
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::MemoryLimit);
    assert!(realm.is_failed());
    realm.shutdown();

    let other = expect_ok(host.start_realm());
    let value = expect_ok(block_on(other.eval(
        "return 3",
        "@test/memory-conversion/other",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(3));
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

struct WakeDispatcher {
    gate: Arc<Gate>,
    timer: Arc<Mutex<Option<HostContinuation>>>,
}

impl HostDispatcher for WakeDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the wake test dispatcher has no model provider",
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

    fn schedule_timer(
        &self,
        _delay_ms: u64,
        continuation: HostContinuation,
        _context: &CallContext,
    ) -> Result<(), LuaHostError> {
        *lock_gate(&self.timer) = Some(continuation);
        Ok(())
    }
}

#[test]
fn a_full_queue_wake_with_release_backlog_resumes_a_sleeping_task() {
    let gate = Arc::new(Gate::new());
    let timer = Arc::new(Mutex::new(None));
    let dispatcher: Arc<dyn HostDispatcher> = Arc::new(WakeDispatcher {
        gate: Arc::clone(&gate),
        timer: Arc::clone(&timer),
    });
    let limits = RealmLimits {
        queue_capacity: 2,
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_limits(dispatcher, limits));
    let realm = expect_ok(host.start_realm());
    expect_ok(block_on(realm.eval(
        r#"
        woke = false
        freya.async.spawn(function()
            freya.async.sleep(5)
            woke = true
        end)
        return true
        "#,
        "@test/wake-spawn",
        CallContext::new(),
    )));
    let continuation = lock_gate(&timer)
        .take()
        .unwrap_or_else(|| panic!("the sleeping task never registered a timer"));

    let blocked_realm = realm.clone();
    let worker = std::thread::spawn(move || {
        block_on(blocked_realm.eval(
            "freya.tools.invoke('gate', {})",
            "@test/wake-gate",
            CallContext::new(),
        ))
    });
    assert!(
        gate.wait_until_entered(),
        "the realm never entered the blocking host operation"
    );
    expect_ok(realm.release_callback(101));
    expect_ok(realm.release_callback(102));
    assert!(
        continuation.complete(HostValue::Null),
        "the timer completion must settle the sleeping task"
    );

    gate.release();
    expect_ok(
        worker
            .join()
            .unwrap_or_else(|_| panic!("gate worker panicked")),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match block_on(realm.eval("return woke", "@test/wake-check", CallContext::new())) {
            Ok(HostValue::Bool(true)) => break,
            Ok(_) => {}
            Err(error) if error.code() == LuaHostErrorCode::QueueFull => {}
            Err(error) => panic!("wake check failed: {error}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the host completion wake was lost behind the release backlog"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    realm.shutdown();
}
