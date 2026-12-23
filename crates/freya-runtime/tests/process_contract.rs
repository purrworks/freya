//! Contract tests for runtime process broker wiring and the `freya.process`
//! SDK over the process adapter, policy and runner seams.
//!
//! These tests drive public runtime APIs with a spy process backend wrapping
//! the real `ProcessAdapter` over a replaceable fake runner and temporary
//! policy directories. They assert the rules the wiring exists to preserve:
//! every run requires a host-declared and host-approved `CapabilityRequest::Process`
//! grant checked before any backend access; accesses are scoped to one exact
//! program key and reused; the host policy controls the executable, working
//! directory and environment while Lua sees none of them; arguments, timeouts,
//! sandbox requirements and output bounds are validated; OS sandbox requests
//! fail closed; adapter failures map to structured `PROCESS_*` codes without
//! leaking paths, environment values or output bytes; revocation, stop, reload
//! and runtime drop call backend hooks; and cancellation or stop during an
//! in-flight process run terminates promptly without hanging.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;

use freya_capabilities::{
    ProcessAccess, ProcessAdapter, ProcessBackend, ProcessError, ProcessErrorCode, ProcessLimits,
    ProcessOutput, ProcessPlan, ProcessPolicy, ProcessRequest, ProcessRunner,
};
use freya_runtime::{
    AppInstanceId, CapabilityDeclaration, CapabilityGrant, CapabilityRequest, HostValue,
    LuaPackage, PackageSource, Runtime, RuntimeErrorCode, RuntimeHandle,
};

use common::{block_on, expect_ok};

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

const APP_ID: &str = "process.app.one";
const OTHER_APP_ID: &str = "process.app.two";
const PLUGIN_ID: &str = "process.plugin.service";

const APP_SOURCE: &str = r#"
local function wrap(fn)
    local ok, result = pcall(fn)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end

freya.app.command("run", function(input)
    return wrap(function()
        local options = { program = input.program, args = input.args }
        if input.timeout_ms ~= nil then
            options.timeout_ms = input.timeout_ms
        end
        if input.sandbox ~= nil then
            options.sandbox = input.sandbox
        end
        local result = freya.process.run(options)
        return {
            success = result.success,
            exit_code = result.exit_code,
            exit_code_nil = result.exit_code == nil,
            stdout = result.stdout,
            stderr = result.stderr,
        }
    end)
end)

freya.app.command("run_binary", function()
    return wrap(function()
        local result = freya.process.run({ program = "tool.echo", args = { "a" } })
        return not result.success
            and result.exit_code == nil
            and result.stdout == string.char(0, 255, 128)
            and result.stderr == string.char(255, 0)
    end)
end)

freya.app.command("probe", function()
    return {
        ok = true,
        value = {
            path_nil = freya.process.path == nil,
            env_nil = freya.process.env == nil,
            cwd_nil = freya.process.cwd == nil,
            token_nil = freya.process.token == nil,
            other_nil = freya.process.other == nil,
        },
    }
end)
"#;

const SERVICE_APP_SOURCE: &str = r#"
freya.app.command("plugin_op", function(input)
    return freya.services.call("process.plugin.service", input)
end)
"#;

const PLUGIN_SOURCE: &str = r#"
freya.context.register_service("process.plugin.service", function(input)
    local ok, result = pcall(function()
        return freya.process.run({ program = input.program, args = input.args })
    end)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end)
"#;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-process-{label}-{}-{counter}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap_or_else(|error| {
            panic!("cannot create temp root `{}`: {error}", path.display())
        });
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedPlan {
    executable: PathBuf,
    args: Vec<String>,
    working_directory: PathBuf,
    environment: BTreeMap<String, String>,
    stdout_limit: usize,
    stderr_limit: usize,
    timeout: Duration,
    has_cancellation: bool,
}

#[derive(Clone)]
enum RunnerOutcome {
    Output(ProcessOutput),
    Error(ProcessError),
}

struct FakeRunner {
    plans: Mutex<Vec<RecordedPlan>>,
    outcome: Mutex<RunnerOutcome>,
    block_until_cancelled: AtomicBool,
    entered: Mutex<Option<SyncSender<()>>>,
    cancelled_signal: Mutex<Option<SyncSender<()>>>,
    cancelled: AtomicBool,
}

impl FakeRunner {
    fn new(output: ProcessOutput) -> Arc<Self> {
        Arc::new(Self {
            plans: Mutex::new(Vec::new()),
            outcome: Mutex::new(RunnerOutcome::Output(output)),
            block_until_cancelled: AtomicBool::new(false),
            entered: Mutex::new(None),
            cancelled_signal: Mutex::new(None),
            cancelled: AtomicBool::new(false),
        })
    }

    fn set_output(&self, stdout: &[u8], stderr: &[u8], exit_code: Option<i32>, success: bool) {
        *lock(&self.outcome) = RunnerOutcome::Output(ProcessOutput::new(
            stdout.to_vec(),
            stderr.to_vec(),
            exit_code,
            success,
        ));
    }

    fn set_error(&self, error: ProcessError) {
        *lock(&self.outcome) = RunnerOutcome::Error(error);
    }

    fn plans(&self) -> Vec<RecordedPlan> {
        lock(&self.plans).clone()
    }
}

impl ProcessRunner for FakeRunner {
    fn run(&self, plan: &ProcessPlan) -> Result<ProcessOutput, ProcessError> {
        lock(&self.plans).push(RecordedPlan {
            executable: plan.executable().to_path_buf(),
            args: plan.args().to_vec(),
            working_directory: plan.working_directory().to_path_buf(),
            environment: plan.environment().clone(),
            stdout_limit: plan.stdout_limit(),
            stderr_limit: plan.stderr_limit(),
            timeout: plan.timeout(),
            has_cancellation: plan.cancellation().is_some(),
        });
        if self.block_until_cancelled.load(Ordering::Acquire) {
            if let Some(entered) = lock(&self.entered).as_ref() {
                let _ = entered.try_send(());
            }
            if let Some(cancellation) = plan.cancellation() {
                if !cancellation.is_cancelled() {
                    block_on(cancellation.cancelled());
                }
            }
            self.cancelled.store(true, Ordering::Release);
            if let Some(signal) = lock(&self.cancelled_signal).as_ref() {
                let _ = signal.try_send(());
            }
            return Err(ProcessError::new(
                ProcessErrorCode::Cancelled,
                "the runner observed cancellation and reaped the child",
            ));
        }
        let outcome = match &*lock(&self.outcome) {
            RunnerOutcome::Output(output) => Ok(output.clone()),
            RunnerOutcome::Error(error) => Err(error.clone()),
        };
        outcome
    }
}

struct SpyProcessBackend {
    inner: ProcessAdapter,
    issue_calls: AtomicUsize,
    revoke_calls: AtomicUsize,
    stop_calls: AtomicUsize,
    issued_subjects: Mutex<Vec<(String, String)>>,
    issued_programs: Mutex<Vec<Vec<String>>>,
    stop_instances: Mutex<Vec<(String, String)>>,
    fail_stop: AtomicBool,
}

impl SpyProcessBackend {
    fn new(inner: ProcessAdapter) -> Arc<Self> {
        Arc::new(Self {
            inner,
            issue_calls: AtomicUsize::new(0),
            revoke_calls: AtomicUsize::new(0),
            stop_calls: AtomicUsize::new(0),
            issued_subjects: Mutex::new(Vec::new()),
            issued_programs: Mutex::new(Vec::new()),
            stop_instances: Mutex::new(Vec::new()),
            fail_stop: AtomicBool::new(false),
        })
    }

    fn count(&self, counter: &AtomicUsize) -> usize {
        counter.load(Ordering::SeqCst)
    }
}

impl ProcessBackend for SpyProcessBackend {
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_programs: &[&str],
    ) -> Result<ProcessAccess, ProcessError> {
        let _ = self.issue_calls.fetch_add(1, Ordering::SeqCst);
        let access = self
            .inner
            .issue_access(app_id, instance_id, approved_programs)?;
        lock(&self.issued_subjects).push((app_id.to_owned(), instance_id.to_owned()));
        lock(&self.issued_programs).push(
            approved_programs
                .iter()
                .map(|program| (*program).to_owned())
                .collect(),
        );
        Ok(access)
    }

    fn revoke_access(&self, access: &ProcessAccess) -> bool {
        let _ = self.revoke_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.revoke_access(access)
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, ProcessError> {
        let _ = self.stop_calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.stop_instances).push((app_id.to_owned(), instance_id.to_owned()));
        if self.fail_stop.load(Ordering::SeqCst) {
            return Err(ProcessError::new(
                ProcessErrorCode::Unavailable,
                "cannot stop instance at /secret/process/root",
            ));
        }
        self.inner.stop_instance(app_id, instance_id)
    }

    fn run(
        &self,
        access: &ProcessAccess,
        request: ProcessRequest,
        cancellation: Option<&freya_kernel::Cancellation>,
    ) -> Result<ProcessOutput, ProcessError> {
        self.inner.run(access, request, cancellation)
    }
}

struct SpyRuntime {
    runtime: Runtime,
    spy: Arc<SpyProcessBackend>,
    echo_path: PathBuf,
    other_path: PathBuf,
    working_directory: PathBuf,
    _root: TempRoot,
}

fn build_policy(root: &Path, limits: ProcessLimits) -> ProcessPolicy {
    let working_directory = root.join("work");
    if let Err(error) = fs::create_dir_all(&working_directory) {
        panic!("cannot create working directory: {error}");
    }
    let policy = match ProcessPolicy::new(limits) {
        Ok(policy) => policy,
        Err(error) => panic!("building process policy failed: {error}"),
    };
    let policy = match policy.with_executable("tool.echo", root.join("bin/tool-echo")) {
        Ok(policy) => policy,
        Err(error) => panic!("adding tool.echo failed: {error}"),
    };
    let policy = match policy.with_executable("tool.other", root.join("bin/tool-other")) {
        Ok(policy) => policy,
        Err(error) => panic!("adding tool.other failed: {error}"),
    };
    let policy = match policy.with_working_directory(working_directory) {
        Ok(policy) => policy,
        Err(error) => panic!("setting working directory failed: {error}"),
    };
    match policy.with_environment("FREYA_TEST_VAR", "host-value") {
        Ok(policy) => policy,
        Err(error) => panic!("setting environment failed: {error}"),
    }
}

fn build_spy_runtime(label: &str, limits: ProcessLimits, runner: Arc<FakeRunner>) -> SpyRuntime {
    let root = TempRoot::new(label);
    let policy = build_policy(root.path(), limits);
    let adapter = match ProcessAdapter::with_runner(policy, runner.clone()) {
        Ok(adapter) => adapter,
        Err(error) => panic!("building the process adapter failed: {error}"),
    };
    // Keep the temporary policy directory alive for the lifetime of the test
    // runtime by leaking the root into the executable paths, then removing it
    // when the returned guard drops.
    let echo_path = root.path().join("bin/tool-echo");
    let other_path = root.path().join("bin/tool-other");
    let working_directory = root.path().join("work");
    let spy = SpyProcessBackend::new(adapter);
    let runtime = Runtime::without_provider_with_process_backend(spy.clone());
    SpyRuntime {
        runtime,
        spy,
        echo_path,
        other_path,
        working_directory,
        _root: root,
    }
}

fn lua_call(
    runtime: &RuntimeHandle,
    instance: &AppInstanceId,
    command: &str,
    input: HostValue,
) -> LuaOutcome {
    let outcome = expect_ok(block_on(runtime.run(instance, command, input)));
    let map = outcome.value();
    let ok = matches!(map.get("ok"), Some(HostValue::Bool(true)));
    let error = map
        .get("error")
        .and_then(HostValue::as_str)
        .unwrap_or("")
        .to_owned();
    LuaOutcome {
        ok,
        value: map.get("value").cloned(),
        error,
    }
}

struct LuaOutcome {
    ok: bool,
    value: Option<HostValue>,
    error: String,
}

struct RunInput {
    program: &'static str,
    args: Vec<&'static str>,
    timeout_ms: Option<i64>,
    sandbox: Option<&'static str>,
}

impl RunInput {
    fn new(program: &'static str) -> Self {
        Self {
            program,
            args: Vec::new(),
            timeout_ms: None,
            sandbox: None,
        }
    }

    fn with_args(mut self, args: &[&'static str]) -> Self {
        self.args = args.to_vec();
        self
    }

    fn with_timeout(mut self, timeout_ms: i64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    fn with_sandbox(mut self, sandbox: &'static str) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    fn into_value(self) -> HostValue {
        let mut map = BTreeMap::new();
        let _previous = map.insert(
            "program".to_owned(),
            HostValue::String(self.program.to_owned()),
        );
        let _previous = map.insert(
            "args".to_owned(),
            HostValue::Array(
                self.args
                    .into_iter()
                    .map(|arg| HostValue::String(arg.to_owned()))
                    .collect(),
            ),
        );
        if let Some(timeout_ms) = self.timeout_ms {
            let _previous = map.insert("timeout_ms".to_owned(), HostValue::Integer(timeout_ms));
        }
        if let Some(sandbox) = self.sandbox {
            let _previous = map.insert("sandbox".to_owned(), HostValue::String(sandbox.to_owned()));
        }
        HostValue::Map(map)
    }
}

fn grant_process(runtime: &RuntimeHandle, instance: &AppInstanceId, plugin: &str) {
    let _subject = expect_ok(runtime.declare_plugin_capabilities(
        instance,
        plugin,
        CapabilityDeclaration::new([CapabilityRequest::Process]),
    ));
    let _effective = expect_ok(runtime.approve_plugin_capabilities(
        instance,
        plugin,
        [CapabilityGrant::Process],
    ));
}

fn app_package(id: &str) -> LuaPackage {
    LuaPackage::new(id, "1.0.0")
        .with_source(PackageSource::inline(APP_SOURCE, format!("@{id}/init.lua")))
}

fn start(runtime: &Runtime, app_id: &str) -> AppInstanceId {
    expect_ok(block_on(runtime.start_app(app_package(app_id), Vec::new())))
}

fn default_output() -> ProcessOutput {
    ProcessOutput::new(b"ok".to_vec(), Vec::new(), Some(0), true)
}

#[test]
fn a_runtime_without_a_process_backend_fails_closed_with_process_unavailable() {
    let runtime = Runtime::without_provider();
    let instance = start(&runtime, APP_ID);
    grant_process(&runtime.handle(), &instance, APP_ID);
    let outcome = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    );
    assert!(!outcome.ok, "a run without a backend must fail closed");
    assert!(
        outcome.error.contains("PROCESS_UNAVAILABLE"),
        "unexpected error: {}",
        outcome.error
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn missing_process_grants_and_unlisted_programs_are_rejected_before_runner_execution() {
    let runner = FakeRunner::new(default_output());
    let spy_runtime = build_spy_runtime("grants", ProcessLimits::default(), runner.clone());
    let runtime = spy_runtime.runtime;
    let spy = spy_runtime.spy;
    let instance = start(&runtime, APP_ID);

    let undeclared = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    );
    assert!(!undeclared.ok);
    assert!(
        undeclared.error.contains("CAPABILITY_UNDECLARED")
            && undeclared.error.contains("PROCESS_REJECTED"),
        "unexpected undeclared error: {}",
        undeclared.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 0);
    assert!(runner.plans().is_empty());

    let _subject = expect_ok(runtime.declare_plugin_capabilities(
        &instance,
        APP_ID,
        CapabilityDeclaration::new([CapabilityRequest::Process]),
    ));
    let declared_only = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    );
    assert!(!declared_only.ok);
    assert!(
        declared_only.error.contains("CAPABILITY_DENIED"),
        "unexpected declared-only error: {}",
        declared_only.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 0);
    assert!(runner.plans().is_empty());

    let _effective = expect_ok(runtime.approve_plugin_capabilities(
        &instance,
        APP_ID,
        [CapabilityGrant::Process],
    ));
    let first = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo")
            .with_args(&["one", "two"])
            .with_timeout(2000)
            .into_value(),
    );
    assert!(first.ok, "approved process run failed: {}", first.error);
    assert_eq!(spy.count(&spy.issue_calls), 1);
    assert_eq!(
        lock(&spy.issued_programs).clone(),
        vec![vec!["tool.echo".to_owned()]],
        "access must be scoped to exactly the requested program"
    );
    let plans = runner.plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].executable, spy_runtime.echo_path);
    assert_eq!(plans[0].args, vec!["one".to_owned(), "two".to_owned()]);
    assert_eq!(plans[0].working_directory, spy_runtime.working_directory);
    assert_eq!(
        plans[0].environment,
        BTreeMap::from([("FREYA_TEST_VAR".to_owned(), "host-value".to_owned())])
    );
    assert_eq!(plans[0].timeout, Duration::from_millis(2000));
    assert!(plans[0].has_cancellation);
    assert_eq!(plans[0].stdout_limit, 1_048_576);
    assert_eq!(plans[0].stderr_limit, 1_048_576);

    let second = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    );
    assert!(second.ok, "second run failed: {}", second.error);
    assert_eq!(spy.count(&spy.issue_calls), 1);
    let plans = runner.plans();
    assert_eq!(
        plans[1].timeout,
        Duration::from_secs(30),
        "omitted timeout must use the adapter default"
    );

    let other = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.other").into_value(),
    );
    assert!(
        other.ok,
        "allowlisted second program failed: {}",
        other.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 2);
    assert_eq!(
        lock(&spy.issued_programs).clone(),
        vec![vec!["tool.echo".to_owned()], vec!["tool.other".to_owned()]],
        "each program must get its own exact access"
    );
    assert_eq!(runner.plans()[2].executable, spy_runtime.other_path);

    let plan_count = runner.plans().len();
    let forbidden = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.forbidden").into_value(),
    );
    assert!(!forbidden.ok);
    assert!(
        forbidden.error.contains("PROCESS_EXECUTABLE_DENIED")
            && forbidden.error.contains("PROCESS_REJECTED"),
        "unexpected executable denial: {}",
        forbidden.error
    );
    assert!(
        !forbidden
            .error
            .contains(&spy_runtime.echo_path.to_string_lossy().to_string()),
        "an executable path must never leak into an error: {}",
        forbidden.error
    );
    assert_eq!(runner.plans().len(), plan_count);
    assert_eq!(lock(&spy.issued_programs).len(), 2);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn process_run_forwards_request_timeout_sandbox_and_binary_result() {
    let runner = FakeRunner::new(default_output());
    let spy_runtime = build_spy_runtime("forward", ProcessLimits::default(), runner.clone());
    let runtime = spy_runtime.runtime;
    let spy = spy_runtime.spy;
    let instance = start(&runtime, APP_ID);
    grant_process(&runtime.handle(), &instance, APP_ID);

    let outcome = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo")
            .with_args(&["one", "two words"])
            .with_timeout(2500)
            .into_value(),
    );
    assert!(outcome.ok, "run failed: {}", outcome.error);
    let value = outcome.value.unwrap_or(HostValue::Null);
    assert_eq!(value.get("success"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("exit_code"), Some(&HostValue::Integer(0)));
    assert_eq!(value.get("exit_code_nil"), Some(&HostValue::Bool(false)));
    assert_eq!(
        value.get("stdout"),
        Some(&HostValue::String("ok".to_owned()))
    );
    assert_eq!(value.get("stderr"), Some(&HostValue::String(String::new())));
    let plans = runner.plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(
        plans[0].args,
        vec!["one".to_owned(), "two words".to_owned()]
    );
    assert_eq!(plans[0].timeout, Duration::from_millis(2500));
    assert_eq!(spy.count(&spy.issue_calls), 1);

    let os_isolation = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo")
            .with_sandbox("os_isolation")
            .into_value(),
    );
    assert!(!os_isolation.ok);
    assert!(
        os_isolation.error.contains("PROCESS_SANDBOX_UNAVAILABLE")
            && os_isolation.error.contains("PROCESS_UNAVAILABLE"),
        "unexpected sandbox error: {}",
        os_isolation.error
    );
    assert_eq!(
        runner.plans().len(),
        1,
        "an OS sandbox request must fail closed before the runner runs"
    );

    runner.set_output(&[0, 255, 128], &[255, 0], None, false);
    let binary = lua_call(&runtime.handle(), &instance, "run_binary", HostValue::Null);
    assert!(binary.ok, "binary process run failed: {}", binary.error);
    assert_eq!(binary.value, Some(HostValue::Bool(true)));

    runner.set_output(b"ok", b"", None, false);
    let failed_exit = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    );
    assert!(
        failed_exit.ok,
        "failed-exit run failed: {}",
        failed_exit.error
    );
    let value = failed_exit.value.unwrap_or(HostValue::Null);
    assert_eq!(value.get("success"), Some(&HostValue::Bool(false)));
    assert_eq!(value.get("exit_code_nil"), Some(&HostValue::Bool(true)));

    let probe = lua_call(&runtime.handle(), &instance, "probe", HostValue::Null);
    assert!(probe.ok);
    let probe_value = probe.value.unwrap_or(HostValue::Null);
    for field in ["path_nil", "env_nil", "cwd_nil", "token_nil", "other_nil"] {
        assert_eq!(
            probe_value.get(field),
            Some(&HostValue::Bool(true)),
            "probe field {field}"
        );
    }
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn process_bounds_arguments_output_and_errors_map_without_leaking_details() {
    let runner = FakeRunner::new(default_output());
    let runtime_handle = build_spy_runtime("bounds", ProcessLimits::default(), runner.clone());
    let runtime = runtime_handle.runtime;
    let instance = start(&runtime, APP_ID);
    grant_process(&runtime.handle(), &instance, APP_ID);

    for input in [
        HostValue::map([
            (
                "program".to_owned(),
                HostValue::String("tool.echo".to_owned()),
            ),
            (
                "args".to_owned(),
                HostValue::Array(vec![HostValue::String(String::new())]),
            ),
        ]),
        HostValue::map([
            (
                "program".to_owned(),
                HostValue::String("tool.echo".to_owned()),
            ),
            (
                "args".to_owned(),
                HostValue::Array(vec![HostValue::String("../escape".to_owned())]),
            ),
        ]),
        HostValue::map([(
            "program".to_owned(),
            HostValue::String("TOOL.Echo".to_owned()),
        )]),
        HostValue::map([
            (
                "program".to_owned(),
                HostValue::String("tool.echo".to_owned()),
            ),
            ("args".to_owned(), HostValue::Array(vec![])),
            ("timeout_ms".to_owned(), HostValue::Integer(0)),
        ]),
        HostValue::map([
            (
                "program".to_owned(),
                HostValue::String("tool.echo".to_owned()),
            ),
            ("args".to_owned(), HostValue::Array(vec![])),
            (
                "sandbox".to_owned(),
                HostValue::String("unconfined".to_owned()),
            ),
        ]),
    ] {
        let outcome = lua_call(&runtime.handle(), &instance, "run", input);
        assert!(!outcome.ok, "invalid input must be rejected");
        assert!(
            outcome.error.contains("VALUE_INVALID") || outcome.error.contains("PROCESS_REJECTED"),
            "unexpected rejection: {}",
            outcome.error
        );
    }
    assert!(runner.plans().is_empty(), "invalid requests must not run");
    expect_ok(block_on(runtime.stop_app(&instance)));

    // Argument count enforced by a stricter host policy rejects before the
    // runner runs; output quota enforcement rejects oversized output without
    // returning its bytes.
    let tight_limits = match ProcessLimits::new(
        1,
        1024,
        4,
        4,
        Duration::from_secs(1),
        Duration::from_secs(2),
    ) {
        Ok(limits) => limits,
        Err(error) => panic!("building tight limits failed: {error}"),
    };
    let tight_runner = FakeRunner::new(ProcessOutput::new(
        b"SECRETOUTPUT".to_vec(),
        b"SECRETERR".to_vec(),
        Some(0),
        true,
    ));
    let tight_runtime = build_spy_runtime("tight", tight_limits, tight_runner.clone());
    let tight = tight_runtime.runtime;
    let tight_instance = start(&tight, APP_ID);
    grant_process(&tight.handle(), &tight_instance, APP_ID);
    let too_many_args = lua_call(
        &tight.handle(),
        &tight_instance,
        "run",
        RunInput::new("tool.echo")
            .with_args(&["one", "two"])
            .into_value(),
    );
    assert!(!too_many_args.ok);
    assert!(
        too_many_args.error.contains("PROCESS_ARGUMENT_DENIED")
            && too_many_args.error.contains("PROCESS_REJECTED"),
        "unexpected argument-limit error: {}",
        too_many_args.error
    );
    assert!(tight_runner.plans().is_empty());

    let oversized_output = lua_call(
        &tight.handle(),
        &tight_instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    );
    assert!(!oversized_output.ok);
    assert!(
        oversized_output
            .error
            .contains("PROCESS_OUTPUT_LIMIT_EXCEEDED")
            && oversized_output.error.contains("PROCESS_REJECTED"),
        "unexpected output-limit error: {}",
        oversized_output.error
    );
    assert!(!oversized_output.error.contains("SECRET"));
    assert!(!oversized_output
        .error
        .contains(&tight_runtime.echo_path.to_string_lossy().to_string()));
    expect_ok(block_on(tight.stop_app(&tight_instance)));

    let error_runner = FakeRunner::new(default_output());
    let error_runtime = build_spy_runtime("errors", ProcessLimits::default(), error_runner.clone());
    let runtime = error_runtime.runtime;
    let instance = start(&runtime, APP_ID);
    grant_process(&runtime.handle(), &instance, APP_ID);
    for (error, expected_code, expected_class) in [
        (
            ProcessError::new(
                ProcessErrorCode::SpawnFailed,
                "cannot spawn /secret/bin/tool SECRET-ENV",
            ),
            "PROCESS_SPAWN_FAILED",
            "PROCESS_FAILED",
        ),
        (
            ProcessError::new(ProcessErrorCode::Timeout, "timeout /secret/path SECRET"),
            "PROCESS_TIMEOUT",
            "PROCESS_FAILED",
        ),
        (
            ProcessError::new(ProcessErrorCode::IoFailed, "io /secret/path SECRET"),
            "PROCESS_IO_FAILED",
            "PROCESS_FAILED",
        ),
        (
            ProcessError::new(ProcessErrorCode::Cancelled, "cancelled /secret/path SECRET"),
            "PROCESS_CANCELLED",
            "CANCELLED",
        ),
        (
            ProcessError::new(
                ProcessErrorCode::OutputLimitExceeded,
                "quota /secret/path SECRET",
            ),
            "PROCESS_OUTPUT_LIMIT_EXCEEDED",
            "PROCESS_REJECTED",
        ),
        (
            ProcessError::new(
                ProcessErrorCode::ExecutableDenied,
                "denied /secret/path SECRET",
            ),
            "PROCESS_EXECUTABLE_DENIED",
            "PROCESS_REJECTED",
        ),
    ] {
        error_runner.set_error(error);
        let outcome = lua_call(
            &runtime.handle(),
            &instance,
            "run",
            RunInput::new("tool.echo").into_value(),
        );
        assert!(!outcome.ok, "error must propagate");
        assert!(
            outcome.error.contains(expected_code) && outcome.error.contains(expected_class),
            "expected {expected_code}/{expected_class}, got: {}",
            outcome.error
        );
        assert!(!outcome.error.contains("SECRET"));
        assert!(!outcome.error.contains("/secret"));
    }
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn plugin_reload_unload_host_revocation_and_stop_revoke_process_access() {
    let runner = FakeRunner::new(default_output());
    let spy_runtime = build_spy_runtime("lifecycle", ProcessLimits::default(), runner.clone());
    let runtime = spy_runtime.runtime;
    let spy = spy_runtime.spy;
    let app_package = LuaPackage::new("process.plugin.app", "1.0.0")
        .require(PLUGIN_ID)
        .with_source(PackageSource::inline(
            SERVICE_APP_SOURCE,
            "@process.plugin.app/init.lua",
        ));
    let plugin_package = LuaPackage::new(PLUGIN_ID, "1.0.0")
        .provide(PLUGIN_ID)
        .with_source(PackageSource::inline(
            PLUGIN_SOURCE,
            "@process.plugin.service/init.lua",
        ));
    let instance = expect_ok(block_on(
        runtime.start_app(app_package, vec![plugin_package.clone()]),
    ));
    // The caller app is the capability principal. A grant on the provider
    // plugin alone must not authorize the delegated service callback.
    grant_process(&runtime.handle(), &instance, PLUGIN_ID);
    let input = RunInput::new("tool.echo")
        .with_args(&["hello"])
        .into_value();
    let undeclared = lua_call(&runtime.handle(), &instance, "plugin_op", input.clone());
    assert!(!undeclared.ok);
    assert!(
        undeclared.error.contains("CAPABILITY_UNDECLARED"),
        "the provider grant must not authorize the caller: {}",
        undeclared.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 0);
    assert!(runner.plans().is_empty());

    grant_process(&runtime.handle(), &instance, "process.plugin.app");
    let working = lua_call(&runtime.handle(), &instance, "plugin_op", input.clone());
    assert!(working.ok, "plugin process run failed: {}", working.error);
    assert_eq!(spy.count(&spy.issue_calls), 1);

    // Revoking the provider's own capability subject never revokes the callers
    // authority, and a provider reload keeps serving the caller's grant.
    let revoked = expect_ok(runtime.revoke_plugin_capabilities(&instance, PLUGIN_ID));
    assert!(revoked >= 1);
    let still_caller = lua_call(&runtime.handle(), &instance, "plugin_op", input.clone());
    assert!(
        still_caller.ok,
        "provider revocation must not revoke the caller: {}",
        still_caller.error
    );
    let reloaded = expect_ok(block_on(
        runtime.reload_plugin(&instance, plugin_package.clone()),
    ));
    assert!(reloaded.previous_generation() != reloaded.generation());
    let after_reload = lua_call(&runtime.handle(), &instance, "plugin_op", input.clone());
    assert!(
        after_reload.ok,
        "reloaded plugin run failed: {}",
        after_reload.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 1);

    let revoke_before = spy.count(&spy.revoke_calls);
    let plan_count = runner.plans().len();
    let _revoked = expect_ok(runtime.revoke_instance_capabilities(&instance));
    assert!(spy.count(&spy.revoke_calls) > revoke_before);
    let denied = lua_call(&runtime.handle(), &instance, "plugin_op", input);
    assert!(!denied.ok);
    assert!(
        denied.error.contains("CAPABILITY_REVOKED"),
        "unexpected instance-revoked error: {}",
        denied.error
    );
    assert_eq!(runner.plans().len(), plan_count);

    expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(spy.count(&spy.stop_calls) >= 1);
    let stops = lock(&spy.stop_instances).clone();
    assert!(
        stops
            .iter()
            .any(|(app, instance_id)| app == "process.plugin.app"
                && instance_id == instance.as_str()),
        "stop must record the exact app and instance identities"
    );

    let error_runner = FakeRunner::new(default_output());
    let error_runtime = build_spy_runtime("stop-error", ProcessLimits::default(), error_runner);
    let error_runtime_handle = error_runtime.runtime;
    let error_spy = error_runtime.spy;
    let error_instance = start(&error_runtime_handle, APP_ID);
    grant_process(&error_runtime_handle.handle(), &error_instance, APP_ID);
    error_spy.fail_stop.store(true, Ordering::SeqCst);
    let stop_error = match block_on(error_runtime_handle.stop_app(&error_instance)) {
        Ok(_) => panic!("a failed process stop must be reported fail-closed"),
        Err(error) => error,
    };
    assert_eq!(stop_error.code(), RuntimeErrorCode::ProcessUnavailable);
    assert!(stop_error.message().contains("PROCESS_UNAVAILABLE"));
    assert!(
        !stop_error.message().contains("/secret/process/root"),
        "stop diagnostics must not leak host paths: {}",
        stop_error.message()
    );
}

#[test]
fn process_runs_are_isolated_per_instance_and_app_and_concurrent_calls_share_access() {
    let runner = FakeRunner::new(default_output());
    let spy_runtime = build_spy_runtime("isolation", ProcessLimits::default(), runner.clone());
    let runtime = spy_runtime.runtime;
    let spy = spy_runtime.spy;
    let first = start(&runtime, APP_ID);
    grant_process(&runtime.handle(), &first, APP_ID);
    let other = start(&runtime, OTHER_APP_ID);
    grant_process(&runtime.handle(), &other, OTHER_APP_ID);
    let second_instance = start(&runtime, APP_ID);
    grant_process(&runtime.handle(), &second_instance, APP_ID);

    for (instance, arg) in [
        (&first, "one"),
        (&other, "two"),
        (&second_instance, "three"),
    ] {
        let outcome = lua_call(
            &runtime.handle(),
            instance,
            "run",
            RunInput::new("tool.echo").with_args(&[arg]).into_value(),
        );
        assert!(outcome.ok, "initial run failed: {}", outcome.error);
    }
    assert_eq!(spy.count(&spy.issue_calls), 3);
    let subjects = lock(&spy.issued_subjects).clone();
    assert_eq!(subjects.len(), 3);
    assert_ne!(subjects[0], subjects[1]);
    assert_ne!(subjects[0], subjects[2]);
    assert_ne!(subjects[1], subjects[2]);

    let mut workers = Vec::new();
    for worker in 0..3 {
        let handle = runtime.handle();
        let instance = first.clone();
        workers.push(thread::spawn(move || {
            for index in 0..4 {
                let arg = format!("worker-{worker}-{index}");
                let outcome = lua_call(
                    &handle,
                    &instance,
                    "run",
                    HostValue::map([
                        (
                            "program".to_owned(),
                            HostValue::String("tool.echo".to_owned()),
                        ),
                        (
                            "args".to_owned(),
                            HostValue::Array(vec![HostValue::String(arg)]),
                        ),
                    ]),
                );
                assert!(outcome.ok, "concurrent run failed: {}", outcome.error);
            }
        }));
    }
    for worker in workers {
        if let Err(error) = worker.join() {
            panic!("concurrent process worker panicked: {error:?}");
        }
    }
    assert_eq!(
        spy.count(&spy.issue_calls),
        3,
        "concurrent runs of one activation must share one program access"
    );

    expect_ok(block_on(runtime.stop_app(&first)));
    let stops = lock(&spy.stop_instances).clone();
    assert!(stops
        .iter()
        .any(|(app, instance_id)| app == APP_ID && instance_id == first.as_str()));
    assert!(
        !stops
            .iter()
            .any(|(app, instance_id)| app == APP_ID && instance_id == second_instance.as_str()),
        "stopping one instance must not stop a sibling instance"
    );
    let still_working = lua_call(
        &runtime.handle(),
        &other,
        "run",
        RunInput::new("tool.echo").into_value(),
    );
    assert!(
        still_working.ok,
        "a sibling app must keep running after another instance stops: {}",
        still_working.error
    );
    expect_ok(block_on(runtime.stop_app(&other)));
    expect_ok(block_on(runtime.stop_app(&second_instance)));
}

#[test]
fn process_runtime_drop_and_dropped_start_cleanup_revoke_access() {
    let runner = FakeRunner::new(default_output());
    let spy_runtime = build_spy_runtime("drop", ProcessLimits::default(), runner);
    let runtime = spy_runtime.runtime;
    let spy = spy_runtime.spy;
    let instance = start(&runtime, APP_ID);
    grant_process(&runtime.handle(), &instance, APP_ID);
    assert!(
        lua_call(
            &runtime.handle(),
            &instance,
            "run",
            RunInput::new("tool.echo").into_value()
        )
        .ok
    );
    assert_eq!(spy.count(&spy.revoke_calls), 0);
    drop(runtime);
    assert!(
        spy.count(&spy.revoke_calls) >= 1,
        "dropping the runtime must revoke issued process accesses"
    );
    assert!(spy.count(&spy.stop_calls) >= 1);

    let dropped_runner = FakeRunner::new(default_output());
    let dropped_runtime = build_spy_runtime("drop-start", ProcessLimits::default(), dropped_runner);
    let dropped_spy = dropped_runtime.spy;
    let waiting_package = app_package(APP_ID).require("missing.drop.service");
    let mut start = Box::pin(
        dropped_runtime
            .runtime
            .start_app(waiting_package, Vec::new()),
    );
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    assert!(matches!(start.as_mut().poll(&mut context), Poll::Pending));
    drop(start);
    assert!(
        dropped_spy.count(&dropped_spy.stop_calls) >= 1,
        "dropping a start future must stop the partially started instance on the process backend"
    );

    let abort_runner = FakeRunner::new(default_output());
    let abort_runtime = build_spy_runtime("abort-start", ProcessLimits::default(), abort_runner);
    let abort_spy = abort_runtime.spy;
    let broken = LuaPackage::new("process.broken.app", "1.0.0").with_source(PackageSource::inline(
        "this is not valid lua !!!",
        "@process.broken.app/init.lua",
    ));
    let abort_error = match block_on(abort_runtime.runtime.start_app(broken, Vec::new())) {
        Ok(_) => panic!("a package that fails to load must not start"),
        Err(error) => error,
    };
    assert!(
        abort_spy.count(&abort_spy.stop_calls) >= 1,
        "an aborted start must stop the partially started instance on the process backend: {abort_error}"
    );
    assert!(
        lock(&abort_spy.stop_instances)
            .iter()
            .any(|(app, _instance)| app == "process.broken.app"),
        "an aborted start must pass the app identity to the backend stop hook"
    );
}

#[test]
fn manifest_process_declarations_need_host_approval() {
    let root = TempRoot::new("manifest");
    let package_root = root.path().join("manifest-app");
    expect_ok(fs::create_dir_all(&package_root));
    let manifest_source = r#"schema = "manifest/v1"
id = "process.manifest.app"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "init.lua"

[capabilities]
process = true
"#;
    expect_ok(fs::write(package_root.join("app.toml"), manifest_source));
    expect_ok(fs::write(package_root.join("init.lua"), APP_SOURCE));
    let manifest = expect_ok(freya_runtime::PackageManifest::parse_file(
        package_root.join("app.toml"),
    ));
    let package = expect_ok(LuaPackage::from_manifest(manifest, &package_root));

    let runner = FakeRunner::new(default_output());
    let spy_runtime = build_spy_runtime("manifest", ProcessLimits::default(), runner);
    let runtime = spy_runtime.runtime;
    let spy = spy_runtime.spy;
    let instance = expect_ok(block_on(runtime.start_app(package, Vec::new())));
    assert!(
        expect_ok(runtime.effective_plugin_capabilities(&instance, "process.manifest.app"))
            .is_empty(),
        "a manifest declaration must never grant authority"
    );
    let denied = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    );
    assert!(!denied.ok);
    assert!(
        denied.error.contains("CAPABILITY_DENIED"),
        "manifest declaration without host approval must deny: {}",
        denied.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 0);

    let _grants = expect_ok(runtime.approve_plugin_capabilities(
        &instance,
        "process.manifest.app",
        [CapabilityGrant::Process],
    ));
    let allowed = lua_call(
        &runtime.handle(),
        &instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    );
    assert!(
        allowed.ok,
        "approved manifest process request must work: {}",
        allowed.error
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn cancelling_a_run_or_stopping_an_instance_during_an_inflight_process_run_returns_promptly() {
    let runner = FakeRunner::new(default_output());
    runner.block_until_cancelled.store(true, Ordering::Release);
    let (entered_tx, entered_rx) = sync_channel(4);
    let (cancelled_tx, cancelled_rx) = sync_channel(4);
    *lock(&runner.entered) = Some(entered_tx);
    *lock(&runner.cancelled_signal) = Some(cancelled_tx);
    let spy_runtime = build_spy_runtime("cancel", ProcessLimits::default(), runner.clone());
    let runtime = spy_runtime.runtime;
    let instance = start(&runtime, APP_ID);
    grant_process(&runtime.handle(), &instance, APP_ID);

    let run = expect_ok(runtime.handle().start_run(
        &instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    ));
    if let Err(error) = entered_rx.recv_timeout(Duration::from_secs(5)) {
        panic!("the process run never reached the runner: {error}");
    }
    run.cancel();
    match block_on(run.wait()) {
        Ok(_) => panic!("a cancelled process run must not complete"),
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::RunCancelled),
    }
    if let Err(error) = cancelled_rx.recv_timeout(Duration::from_secs(5)) {
        panic!("the runner never observed cancellation: {error}");
    }
    assert!(runner.cancelled.load(Ordering::SeqCst));

    runner.cancelled.store(false, Ordering::SeqCst);
    let run = expect_ok(runtime.handle().start_run(
        &instance,
        "run",
        RunInput::new("tool.echo").into_value(),
    ));
    if let Err(error) = entered_rx.recv_timeout(Duration::from_secs(5)) {
        panic!("the second process run never reached the runner: {error}");
    }
    expect_ok(block_on(runtime.stop_app(&instance)));
    let outcome = block_on(run.wait());
    assert!(
        outcome.is_err(),
        "stopping the instance must fail the in-flight process run"
    );
    if let Err(error) = cancelled_rx.recv_timeout(Duration::from_secs(5)) {
        panic!("stopping the instance did not cancel the runner: {error}");
    }
    assert!(runner.cancelled.load(Ordering::SeqCst));
    assert_eq!(runner.plans().len(), 2);
}
