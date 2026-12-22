//! The immutable `freya.process` Lua SDK over the host process seam.
//!
//! These tests drive a controlled [`HostDispatcher`] and assert the rules the
//! SDK exists to preserve: the module is immutable, only the closed bounded
//! `run` operation exists, program keys, argument arrays, timeouts and the
//! closed sandbox requirement are validated before dispatch, caller identity
//! always comes from the Rust-owned call context, cancellation is observed
//! before and after the host call, structured host errors propagate, and Lua
//! cannot reach an executable path, working directory, environment, grant,
//! access token or runner.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use freya_lua_host::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostProcessOutput,
    HostProcessRequest, HostProcessSandbox, HostValue, LuaHost, LuaHostError, LuaHostErrorCode,
    RealmLimits, ValueLimits, MAX_PROCESS_ARGUMENTS, MAX_PROCESS_ARGUMENT_BYTES,
    MAX_PROCESS_PROGRAM_BYTES, MAX_PROCESS_STDOUT_BYTES, MAX_PROCESS_TIMEOUT_MS,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedCall {
    program: String,
    args: Vec<String>,
    timeout: Option<Duration>,
    sandbox: HostProcessSandbox,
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

struct ProcessDispatcher {
    calls: Mutex<Vec<RecordedCall>>,
    cancel_on_run: AtomicBool,
    fail_code: Option<LuaHostErrorCode>,
    exit_code: Option<i32>,
    success: bool,
    oversized_stdout: AtomicBool,
}

impl ProcessDispatcher {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            cancel_on_run: AtomicBool::new(false),
            fail_code: None,
            exit_code: Some(0),
            success: true,
            oversized_stdout: AtomicBool::new(false),
        }
    }

    fn with_failure(code: LuaHostErrorCode) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            cancel_on_run: AtomicBool::new(false),
            fail_code: Some(code),
            exit_code: None,
            success: false,
            oversized_stdout: AtomicBool::new(false),
        }
    }

    fn calls(&self) -> Vec<RecordedCall> {
        lock(&self.calls).clone()
    }
}

impl HostDispatcher for ProcessDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the process dispatcher has no model provider",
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
            "the process dispatcher has no tools",
        ))
    }

    fn process_run(
        &self,
        request: HostProcessRequest,
        context: &CallContext,
    ) -> Result<HostProcessOutput, LuaHostError> {
        lock(&self.calls).push(RecordedCall {
            program: request.program.clone(),
            args: request.args.clone(),
            timeout: request.timeout,
            sandbox: request.sandbox,
            app_id: context.app_id().map(str::to_owned),
            instance_id: context.instance_id().map(str::to_owned),
            plugin_id: context.plugin_id().map(str::to_owned),
            run_id: context.run_id().map(str::to_owned),
        });
        if self.cancel_on_run.load(Ordering::Acquire) {
            context.cancellation().cancel();
        }
        if let Some(code) = self.fail_code {
            return Err(LuaHostError::new(
                code,
                "the host process operation failed without leaking paths or output",
            ));
        }
        if self.oversized_stdout.load(Ordering::Acquire) {
            return Ok(HostProcessOutput {
                stdout: vec![b'x'; MAX_PROCESS_STDOUT_BYTES + 1],
                stderr: Vec::new(),
                exit_code: Some(0),
                success: true,
            });
        }
        let _ = context;
        Ok(HostProcessOutput {
            stdout: vec![b'o', 0, 255],
            stderr: vec![b'e', b'r', b'r'],
            exit_code: self.exit_code,
            success: self.success,
        })
    }
}

fn process_context() -> CallContext {
    CallContext::new()
        .with_app("process.app")
        .with_instance("process.instance")
        .with_run("process.run")
        .with_plugin("process.plugin")
}

fn eval_process(
    realm: &freya_lua_host::RealmHandle,
    source: &str,
) -> Result<HostValue, LuaHostError> {
    block_on(realm.eval(source, "@test/process/sdk.lua", process_context()))
}

#[test]
fn freya_process_is_immutable_and_absent_default_reports_host_unavailable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    for source in [
        "freya.process = {}",
        "freya.process.run = function() end",
        "freya.process.program = 'tool.echo'",
        "freya.process.path = '/bin/sh'",
    ] {
        let error = expect_err(eval_process(&realm, source));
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
        expect_ok(eval_process(
            &realm,
            "return type(freya.process.run) == 'function'"
        )),
        HostValue::Bool(true)
    );
    assert_eq!(
        expect_ok(eval_process(
            &realm,
            "return freya.process.path == nil and freya.process.env == nil and freya.process.cwd == nil and freya.process.token == nil"
        )),
        HostValue::Bool(true)
    );
    let error = expect_err(eval_process(
        &realm,
        "return freya.process.run({ program = 'tool.echo' })",
    ));
    assert_eq!(error.code(), LuaHostErrorCode::HostUnavailable);
    realm.shutdown();
}

#[test]
fn process_run_forwards_closed_options_binary_output_timeout_sandbox_and_context() {
    let dispatcher = Arc::new(ProcessDispatcher::new());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let value = expect_ok(eval_process(
        &realm,
        r#"
        local first = freya.process.run({
            program = "tool.echo",
            args = { "one", "two words" },
            timeout_ms = 2500,
        })
        local second = freya.process.run({
            program = "tool.echo",
            sandbox = "os_isolation",
        })
        return {
            success = first.success,
            exit_code = first.exit_code,
            stdout_equal = first.stdout == string.char(111, 0, 255),
            stderr_equal = first.stderr == 'err',
            second_success = second.success,
        }
        "#,
    ));
    assert_eq!(value.get("success"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("exit_code"), Some(&HostValue::Integer(0)));
    assert_eq!(value.get("stdout_equal"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("stderr_equal"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("second_success"), Some(&HostValue::Bool(true)));

    let calls = dispatcher.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0],
        RecordedCall {
            program: "tool.echo".to_owned(),
            args: vec!["one".to_owned(), "two words".to_owned()],
            timeout: Some(Duration::from_millis(2500)),
            sandbox: HostProcessSandbox::HostPolicyOnly,
            app_id: Some("process.app".to_owned()),
            instance_id: Some("process.instance".to_owned()),
            plugin_id: Some("process.plugin".to_owned()),
            run_id: Some("process.run".to_owned()),
        }
    );
    assert_eq!(
        calls[1],
        RecordedCall {
            program: "tool.echo".to_owned(),
            args: Vec::new(),
            timeout: None,
            sandbox: HostProcessSandbox::OsIsolation,
            app_id: Some("process.app".to_owned()),
            instance_id: Some("process.instance".to_owned()),
            plugin_id: Some("process.plugin".to_owned()),
            run_id: Some("process.run".to_owned()),
        }
    );
    realm.shutdown();

    let mut failed_dispatcher = ProcessDispatcher::new();
    failed_dispatcher.exit_code = None;
    failed_dispatcher.success = false;
    let failed_dispatcher: Arc<dyn HostDispatcher> = Arc::new(failed_dispatcher);
    let failed_host = LuaHost::new(failed_dispatcher);
    let failed_realm = expect_ok(failed_host.start_realm());
    let failed = expect_ok(eval_process(
        &failed_realm,
        r#"
        local result = freya.process.run({ program = "tool.echo" })
        return { success = result.success, exit_nil = result.exit_code == nil }
        "#,
    ));
    assert_eq!(failed.get("success"), Some(&HostValue::Bool(false)));
    assert_eq!(failed.get("exit_nil"), Some(&HostValue::Bool(true)));
    failed_realm.shutdown();
}

#[test]
fn process_arguments_are_closed_and_bounded_before_dispatch() {
    let dispatcher = Arc::new(ProcessDispatcher::new());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let invalid = [
        "freya.process.run()",
        "freya.process.run({ program = 'tool.echo' }, {})",
        "freya.process.run('tool.echo')",
        "freya.process.run({})",
        "freya.process.run({ program = 42 })",
        "freya.process.run({ program = '' })",
        "freya.process.run({ program = 'TOOL.echo' })",
        "freya.process.run({ program = '/bin/echo' })",
        "freya.process.run({ program = 'tool.echo', path = '/bin/echo' })",
        "freya.process.run({ program = 'tool.echo', env = { A = 'b' } })",
        "freya.process.run({ program = 'tool.echo', cwd = '/tmp' })",
        "freya.process.run({ program = 'tool.echo', args = 'one' })",
        "freya.process.run({ program = 'tool.echo', args = { key = 'one' } })",
        "freya.process.run({ program = 'tool.echo', args = { 42 } })",
        "freya.process.run({ program = 'tool.echo', args = { '' } })",
        "freya.process.run({ program = 'tool.echo', args = { 'a' .. string.char(0) } })",
        "freya.process.run({ program = 'tool.echo', args = { 'a' .. string.char(10) } })",
        "freya.process.run({ program = 'tool.echo', args = { '../escape' } })",
        "freya.process.run({ program = 'tool.echo', args = { 'a/../b' } })",
        "freya.process.run({ program = 'tool.echo', args = { [1] = 'a', [3] = 'c' } })",
        "freya.process.run({ program = 'tool.echo', args = { [0] = 'a' } })",
        "freya.process.run({ program = 'tool.echo', timeout_ms = 0 })",
        "freya.process.run({ program = 'tool.echo', timeout_ms = -1 })",
        "freya.process.run({ program = 'tool.echo', timeout_ms = 1.5 })",
        "freya.process.run({ program = 'tool.echo', timeout_ms = '5' })",
        "freya.process.run({ program = 'tool.echo', sandbox = 'unconfined' })",
        "freya.process.run({ program = 'tool.echo', sandbox = 42 })",
        "freya.process.run({ program = 'tool.echo', sandbox = string.char(255) })",
    ];
    for source in invalid {
        let error = expect_err(eval_process(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "`{source}` must reject with VALUE_INVALID"
        );
    }

    let oversized_sources = [
        format!(
            "freya.process.run({{ program = string.rep('a', {}) }})",
            MAX_PROCESS_PROGRAM_BYTES + 1
        ),
        format!(
            "local args = {{}} for i = 1, {} do args[i] = 'a' end return freya.process.run({{ program = 'tool.echo', args = args }})",
            MAX_PROCESS_ARGUMENTS + 1
        ),
        format!(
            "freya.process.run({{ program = 'tool.echo', args = {{ string.rep('a', {}) }} }})",
            MAX_PROCESS_ARGUMENT_BYTES + 1
        ),
        format!(
            "freya.process.run({{ program = 'tool.echo', timeout_ms = {} }})",
            MAX_PROCESS_TIMEOUT_MS + 1
        ),
    ];
    for source in &oversized_sources {
        let error = expect_err(eval_process(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueLimitExceeded,
            "`{source}` must reject with VALUE_LIMIT_EXCEEDED"
        );
    }
    assert!(
        dispatcher.calls().is_empty(),
        "invalid process arguments must never reach the host dispatcher"
    );

    let limits = RealmLimits {
        value_limits: ValueLimits::new(4, 4, 8),
        ..RealmLimits::default()
    };
    let limited_host = expect_ok(LuaHost::with_limits(dispatcher.clone(), limits));
    let limited = expect_ok(limited_host.start_realm());
    let error = expect_err(eval_process(
        &limited,
        "freya.process.run({ program = 'tool.echo', args = { '123456789' } })",
    ));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    let accepted = expect_ok(eval_process(
        &limited,
        "local r = freya.process.run({ program = 'tool.echo', args = { '12345678' } }) return r.success",
    ));
    assert_eq!(accepted, HostValue::Bool(true));
    assert_eq!(dispatcher.calls().len(), 1);
    realm.shutdown();
    limited.shutdown();
}

#[test]
fn process_cancellation_is_observed_before_and_after_the_host_call() {
    let dispatcher = Arc::new(ProcessDispatcher::new());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled_context = process_context().with_cancellation(cancellation);
    let error = expect_err(block_on(realm.eval(
        "freya.process.run({ program = 'tool.echo' })",
        "@test/process/cancelled-before",
        cancelled_context,
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(
        dispatcher.calls().is_empty(),
        "a pre-cancelled call must not reach the host dispatcher"
    );

    dispatcher.cancel_on_run.store(true, Ordering::Release);
    let error = expect_err(eval_process(
        &realm,
        "return freya.process.run({ program = 'tool.echo' })",
    ));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(error.message().contains("after cancellation"));
    assert_eq!(dispatcher.calls().len(), 1);
    realm.shutdown();
}

#[test]
fn process_host_errors_propagate_as_structured_codes_without_leaking_data() {
    for code in [
        LuaHostErrorCode::ProcessUnavailable,
        LuaHostErrorCode::ProcessRejected,
        LuaHostErrorCode::ProcessFailed,
    ] {
        let dispatcher = Arc::new(ProcessDispatcher::with_failure(code));
        let host: Arc<dyn HostDispatcher> = dispatcher.clone();
        let host = LuaHost::new(host);
        let realm = expect_ok(host.start_realm());
        let error = expect_err(eval_process(
            &realm,
            "return freya.process.run({ program = 'tool.echo', args = { 'secret-argument' } })",
        ));
        assert_eq!(error.code(), code);
        assert!(!error.message().contains("secret-argument"));
        realm.shutdown();
    }
}

#[test]
fn process_output_bound_is_enforced_before_returning_to_lua() {
    let dispatcher = Arc::new(ProcessDispatcher::new());
    dispatcher.oversized_stdout.store(true, Ordering::Release);
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(eval_process(
        &realm,
        "return freya.process.run({ program = 'tool.echo' })",
    ));
    assert_eq!(error.code(), LuaHostErrorCode::ProcessRejected);
    assert!(error.message().contains("byte bound"));
    assert_eq!(dispatcher.calls().len(), 1);
    realm.shutdown();
}
