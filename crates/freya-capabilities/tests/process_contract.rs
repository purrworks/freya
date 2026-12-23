//! Contract tests for the host-issued process capability adapter.
//!
//! These tests drive the public `freya-capabilities` process API from outside
//! the crate. Policy and authority tests use a deterministic recording runner
//! to prove denial happens before execution; real `std::process::Command`
//! tests use the test executable itself as a host-allowlisted helper to check
//! bounded output capture, quota termination, deadline and cancellation
//! kill/reap behaviour, exit reporting and spawn failures on every platform.
//! The helper entry only acts when the parent passes both its exact test
//! filter with the child-only argument after `--` and the child helper
//! environment marker, so ambient environment variables never turn a normal
//! test process into a helper that exits or sleeps.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use freya_capabilities::{
    ProcessAccess, ProcessAdapter, ProcessBackend, ProcessError, ProcessErrorCode, ProcessLimits,
    ProcessOutput, ProcessPlan, ProcessPolicy, ProcessRequest, ProcessRunner, ProcessSandbox,
};
use freya_kernel::Cancellation;

const HELPER_ENV: &str = "FREYA_PROCESS_CONTRACT_HELPER";
const CHILD_ENV: &str = "FREYA_PROCESS_CONTRACT_CHILD";
const PIDFILE_ENV: &str = "FREYA_PROCESS_CONTRACT_PIDFILE";
const HELPER_TEST_NAME: &str = "process_helper_entry";
const HELPER_CHILD_ARGUMENT: &str = "--freya-process-contract-helper";

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_err<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> E {
    match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    }
}

fn expect_code<T>(
    result: Result<T, ProcessError>,
    code: ProcessErrorCode,
    context: &str,
) -> ProcessError {
    let error = expect_err(result, context);
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(
        !error.message().is_empty(),
        "{context}: empty error message"
    );
    error
}

fn join<T>(handle: JoinHandle<T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(_) => panic!("process worker thread panicked"),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn current_exe() -> PathBuf {
    match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => panic!("cannot resolve the test executable: {error}"),
    }
}

fn helper_args() -> Vec<String> {
    vec![
        "--exact".to_owned(),
        HELPER_TEST_NAME.to_owned(),
        "--nocapture".to_owned(),
        "--".to_owned(),
        HELPER_CHILD_ARGUMENT.to_owned(),
    ]
}

fn is_child_helper_invocation() -> bool {
    let mut args = std::env::args().skip(1);
    let mut exact_helper = false;
    let mut child_argument = false;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--exact" => {
                exact_helper = args.next().as_deref() == Some(HELPER_TEST_NAME);
            }
            "--" => {
                child_argument = args.any(|rest| rest == HELPER_CHILD_ARGUMENT);
                break;
            }
            _ => {}
        }
    }
    exact_helper && child_argument && std::env::var(CHILD_ENV).is_ok_and(|value| value == "1")
}

fn helper_request() -> ProcessRequest {
    expect_ok(
        ProcessRequest::new("helper", helper_args()),
        "valid helper process request",
    )
}

fn build_policy(limits: ProcessLimits, programs: &[&str], envs: &[(&str, &str)]) -> ProcessPolicy {
    let mut policy = expect_ok(ProcessPolicy::new(limits), "process policy");
    for program in programs {
        policy = expect_ok(
            policy.with_executable(*program, current_exe()),
            "allowlisted executable",
        );
    }
    policy = expect_ok(
        policy.with_working_directory(std::env::temp_dir()),
        "fixed working directory",
    );
    for (name, value) in envs {
        policy = expect_ok(policy.with_environment(*name, *value), "host environment");
    }
    if envs.iter().any(|(name, _)| *name == HELPER_ENV) {
        policy = expect_ok(
            policy.with_environment(CHILD_ENV, "1"),
            "child helper marker environment",
        );
    }
    if let Ok(system_root) = std::env::var("SystemRoot") {
        policy = expect_ok(
            policy.with_environment("SystemRoot", system_root),
            "system root environment",
        );
    }
    policy
}

fn helper_policy(mode: &str) -> ProcessPolicy {
    build_policy(ProcessLimits::default(), &["helper"], &[(HELPER_ENV, mode)])
}

fn issue(
    adapter: &ProcessAdapter,
    app_id: &str,
    instance_id: &str,
    programs: &[&str],
) -> ProcessAccess {
    expect_ok(
        adapter.issue_access(app_id, instance_id, programs),
        "issue process access",
    )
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
    cancellation_present: bool,
}

struct RecordingRunner {
    calls: AtomicUsize,
    plans: Mutex<Vec<RecordedPlan>>,
    output: Mutex<ProcessOutput>,
}

impl RecordingRunner {
    fn output(output: ProcessOutput) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            plans: Mutex::new(Vec::new()),
            output: Mutex::new(output),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn plans(&self) -> Vec<RecordedPlan> {
        lock(&self.plans).clone()
    }
}

impl ProcessRunner for RecordingRunner {
    fn run(&self, plan: &ProcessPlan) -> Result<ProcessOutput, ProcessError> {
        let _ = self.calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.plans).push(RecordedPlan {
            executable: plan.executable().to_path_buf(),
            args: plan.args().to_vec(),
            working_directory: plan.working_directory().to_path_buf(),
            environment: plan.environment().clone(),
            stdout_limit: plan.stdout_limit(),
            stderr_limit: plan.stderr_limit(),
            timeout: plan.timeout(),
            cancellation_present: plan.cancellation().is_some(),
        });
        Ok(lock(&self.output).clone())
    }
}

struct BlockingRunner {
    entered: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl BlockingRunner {
    fn new(entered: mpsc::Sender<()>, release: mpsc::Receiver<()>) -> Self {
        Self {
            entered: Mutex::new(Some(entered)),
            release: Mutex::new(release),
        }
    }
}

impl ProcessRunner for BlockingRunner {
    fn run(&self, _plan: &ProcessPlan) -> Result<ProcessOutput, ProcessError> {
        if let Some(sender) = lock(&self.entered).take() {
            let _ = sender.send(());
        }
        match lock(&self.release).recv() {
            Ok(()) => Ok(ProcessOutput::new(
                b"done".to_vec(),
                Vec::new(),
                Some(0),
                true,
            )),
            Err(_) => Err(ProcessError::new(
                ProcessErrorCode::IoFailed,
                "the test release channel closed",
            )),
        }
    }
}

/// Child-only helper entry executed by [`ProcessAdapter::run`].
///
/// The parent passes the exact test filter, a child-only argument after `--`
/// and the child marker environment. A normal test run with ambient helper
/// environment variables present does not satisfy the parent-spawned
/// arguments and returns immediately without writing, sleeping or exiting.
#[test]
fn process_helper_entry() {
    if !is_child_helper_invocation() {
        return;
    }
    let mode = match std::env::var(HELPER_ENV) {
        Ok(mode) => mode,
        Err(_) => return,
    };
    match mode.as_str() {
        "print" => {
            let _ = std::io::stdout().write_all(b"helper-stdout");
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().write_all(b"helper-stderr");
            let _ = std::io::stderr().flush();
            std::process::exit(0);
        }
        "fail" => {
            let _ = std::io::stdout().write_all(b"helper-failing-stdout");
            let _ = std::io::stdout().flush();
            std::process::exit(3);
        }
        "flood" => {
            let chunk = [b'x'; 4096];
            let mut stdout = std::io::stdout();
            loop {
                if stdout.write_all(&chunk).is_err() {
                    std::process::exit(1);
                }
            }
        }
        "flood-stderr" => {
            let chunk = [b'y'; 4096];
            let mut stderr = std::io::stderr();
            loop {
                if stderr.write_all(&chunk).is_err() {
                    std::process::exit(1);
                }
            }
        }
        "sleep-pid" => {
            if let Ok(path) = std::env::var(PIDFILE_ENV) {
                let _ = std::fs::write(path, std::process::id().to_string());
            }
            thread::sleep(Duration::from_secs(30));
            std::process::exit(0);
        }
        _ => std::process::exit(2),
    }
}

#[test]
fn ambient_helper_environment_without_the_child_argument_is_inert() {
    let output = expect_ok(
        std::process::Command::new(current_exe())
            .args(["--exact", HELPER_TEST_NAME, "--nocapture"])
            .env(HELPER_ENV, "fail")
            .env(CHILD_ENV, "1")
            .output(),
        "spawn ambient helper probe",
    );
    assert!(
        output.status.success(),
        "ambient helper environment must not run the helper exit path: {output:?}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("helper-failing-stdout"),
        "ambient helper environment must not execute helper output: {stdout}"
    );
}

#[test]
fn error_codes_have_stable_process_spellings() {
    let cases = [
        (ProcessErrorCode::InvalidConfig, "PROCESS_INVALID_CONFIG"),
        (
            ProcessErrorCode::InvalidIdentity,
            "PROCESS_INVALID_IDENTITY",
        ),
        (ProcessErrorCode::InvalidRequest, "PROCESS_INVALID_REQUEST"),
        (ProcessErrorCode::ArgumentDenied, "PROCESS_ARGUMENT_DENIED"),
        (ProcessErrorCode::AccessDenied, "PROCESS_ACCESS_DENIED"),
        (ProcessErrorCode::Revoked, "PROCESS_REVOKED"),
        (
            ProcessErrorCode::ExecutableDenied,
            "PROCESS_EXECUTABLE_DENIED",
        ),
        (
            ProcessErrorCode::SandboxUnavailable,
            "PROCESS_SANDBOX_UNAVAILABLE",
        ),
        (
            ProcessErrorCode::OutputLimitExceeded,
            "PROCESS_OUTPUT_LIMIT_EXCEEDED",
        ),
        (ProcessErrorCode::Timeout, "PROCESS_TIMEOUT"),
        (ProcessErrorCode::Cancelled, "PROCESS_CANCELLED"),
        (ProcessErrorCode::SpawnFailed, "PROCESS_SPAWN_FAILED"),
        (ProcessErrorCode::IoFailed, "PROCESS_IO_FAILED"),
        (ProcessErrorCode::Unavailable, "PROCESS_UNAVAILABLE"),
    ];
    for (code, spelling) in cases {
        assert_eq!(code.as_str(), spelling);
        assert_eq!(code.to_string(), spelling);
        let error = ProcessError::new(code, "detail");
        assert_eq!(error.code(), code);
        assert_eq!(error.message(), "detail");
        assert_eq!(error.to_string(), format!("[{spelling}] detail"));
    }
}

#[test]
fn policy_configuration_rejects_unusable_limits_paths_and_environment() {
    for limits in [
        ProcessLimits::new(
            0,
            1,
            1,
            1,
            Duration::from_millis(1),
            Duration::from_millis(2),
        ),
        ProcessLimits::new(
            1,
            0,
            1,
            1,
            Duration::from_millis(1),
            Duration::from_millis(2),
        ),
        ProcessLimits::new(
            1,
            1,
            0,
            1,
            Duration::from_millis(1),
            Duration::from_millis(2),
        ),
        ProcessLimits::new(
            1,
            1,
            1,
            0,
            Duration::from_millis(1),
            Duration::from_millis(2),
        ),
        ProcessLimits::new(1, 1, 1, 1, Duration::ZERO, Duration::from_millis(2)),
        ProcessLimits::new(1, 1, 1, 1, Duration::from_millis(1), Duration::ZERO),
        ProcessLimits::new(
            1,
            1,
            1,
            1,
            Duration::from_millis(3),
            Duration::from_millis(2),
        ),
    ] {
        expect_code(
            limits,
            ProcessErrorCode::InvalidConfig,
            "invalid process limits",
        );
    }

    let limits = ProcessLimits::default();
    let empty = expect_ok(ProcessPolicy::new(limits), "empty policy");
    expect_code(
        ProcessAdapter::new(empty.clone()),
        ProcessErrorCode::InvalidConfig,
        "policy with no executable",
    );
    let no_directory = expect_ok(
        empty.with_executable("helper", current_exe()),
        "policy with executable only",
    );
    expect_code(
        ProcessAdapter::new(no_directory),
        ProcessErrorCode::InvalidConfig,
        "policy with no working directory",
    );

    for invalid in [
        PathBuf::from("relative/program"),
        PathBuf::from("/usr/../bin/program"),
        PathBuf::from("/usr/./bin/program"),
        PathBuf::from("/"),
        PathBuf::from("/bin/\tprogram"),
        PathBuf::new(),
    ] {
        expect_code(
            expect_ok(ProcessPolicy::new(limits), "policy").with_executable("helper", invalid),
            ProcessErrorCode::InvalidConfig,
            "invalid executable path",
        );
    }
    for invalid in [
        "",
        "../helper",
        "Upper",
        "bad/name",
        "bad..name",
        "-leading",
    ] {
        expect_code(
            expect_ok(ProcessPolicy::new(limits), "policy").with_executable(invalid, current_exe()),
            ProcessErrorCode::InvalidConfig,
            "invalid program key",
        );
    }
    let duplicate = expect_ok(
        expect_ok(ProcessPolicy::new(limits), "policy").with_executable("helper", current_exe()),
        "first program",
    );
    expect_code(
        duplicate.with_executable("helper", current_exe()),
        ProcessErrorCode::InvalidConfig,
        "duplicate program key",
    );
    for invalid in [
        PathBuf::from("relative/dir"),
        PathBuf::from("/tmp/../tmp"),
        PathBuf::from("/tmp/./dir"),
        PathBuf::from("/tmp/\ndir"),
        PathBuf::new(),
    ] {
        expect_code(
            expect_ok(ProcessPolicy::new(limits), "policy").with_working_directory(invalid),
            ProcessErrorCode::InvalidConfig,
            "invalid working directory",
        );
    }

    let base = expect_ok(ProcessPolicy::new(limits), "policy");
    for invalid in ["", "1BAD", "BAD-NAME", "BAD=NAME", "BÄD", "BAD NAME"] {
        expect_code(
            base.clone().with_environment(invalid, "value"),
            ProcessErrorCode::InvalidConfig,
            "invalid environment name",
        );
    }
    for invalid in ["value\nline", "value\tcolumn", "value\0nul"] {
        expect_code(
            base.clone().with_environment("GOOD_NAME", invalid),
            ProcessErrorCode::InvalidConfig,
            "invalid environment value",
        );
    }
    let with_env = expect_ok(base.clone().with_environment("GOOD_NAME", "value"), "env");
    expect_code(
        with_env.with_environment("GOOD_NAME", "other"),
        ProcessErrorCode::InvalidConfig,
        "duplicate environment name",
    );
    let overlong_value = "v".repeat(4097);
    expect_code(
        base.clone().with_environment("GOOD_NAME", overlong_value),
        ProcessErrorCode::InvalidConfig,
        "overlong environment value",
    );
    let mut many = base;
    for index in 0..64 {
        many = expect_ok(
            many.with_environment(format!("VAR_{index}"), "value"),
            "bounded environment entry",
        );
    }
    expect_code(
        many.with_environment("VAR_64", "value"),
        ProcessErrorCode::InvalidConfig,
        "too many environment variables",
    );
}

#[test]
fn requests_reject_empty_traversal_and_unsafe_arguments() {
    let no_args = Vec::<String>::new();
    let mut invalid_programs = vec![
        String::new(),
        "../helper".to_owned(),
        "/bin/sh".to_owned(),
        "Upper".to_owned(),
        "bad/name".to_owned(),
        "bad..name".to_owned(),
    ];
    invalid_programs.push("p".repeat(129));
    for invalid in invalid_programs {
        expect_code(
            ProcessRequest::new(invalid, no_args.clone()),
            ProcessErrorCode::InvalidRequest,
            "invalid program key",
        );
    }
    for invalid in [
        "",
        "..",
        "../escape",
        "a/../b",
        "a\\..\\b",
        "line\nbreak",
        "tab\there",
        "nul\0byte",
    ] {
        expect_code(
            ProcessRequest::new("helper", [invalid]),
            ProcessErrorCode::ArgumentDenied,
            "unsafe process argument",
        );
    }
    let request = expect_ok(
        ProcessRequest::new("helper", ["--flag", "literal;value"]),
        "valid request",
    );
    assert_eq!(request.program(), "helper");
    assert_eq!(request.args(), ["--flag", "literal;value"]);
    assert_eq!(request.sandbox(), ProcessSandbox::HostPolicyOnly);
    assert_eq!(request.timeout(), None);
    let debug = format!("{request:?}");
    assert!(!debug.contains("literal;value"), "{debug}");
    expect_code(
        request.clone().with_timeout(Duration::ZERO),
        ProcessErrorCode::InvalidRequest,
        "zero process timeout",
    );
    let timed = expect_ok(
        request.with_timeout(Duration::from_millis(150)),
        "timed request",
    );
    assert_eq!(timed.timeout(), Some(Duration::from_millis(150)));
    let isolated = timed.with_sandbox(ProcessSandbox::OsIsolation);
    assert_eq!(isolated.sandbox(), ProcessSandbox::OsIsolation);
}

#[test]
fn authority_allowlist_argument_and_sandbox_denials_precede_the_runner() {
    let limits = expect_ok(
        ProcessLimits::new(
            2,
            4,
            8,
            8,
            Duration::from_millis(100),
            Duration::from_millis(200),
        ),
        "bounded process limits",
    );
    let policy = build_policy(limits, &["alpha", "beta"], &[(HELPER_ENV, "print")]);
    let debug_policy = format!("{policy:?}");
    assert!(!debug_policy.contains("print"), "{debug_policy}");
    let runner = Arc::new(RecordingRunner::output(ProcessOutput::new(
        b"ok".to_vec(),
        b"err".to_vec(),
        Some(0),
        true,
    )));
    let adapter = expect_ok(
        ProcessAdapter::with_runner(
            policy.clone(),
            Arc::clone(&runner) as Arc<dyn ProcessRunner>,
        ),
        "process adapter",
    );
    let foreign_runner = Arc::new(RecordingRunner::output(ProcessOutput::new(
        Vec::new(),
        Vec::new(),
        Some(0),
        true,
    )));
    let foreign = expect_ok(
        ProcessAdapter::with_runner(
            policy,
            Arc::clone(&foreign_runner) as Arc<dyn ProcessRunner>,
        ),
        "foreign process adapter",
    );
    let access = issue(&adapter, "lua.process.app", "freya.instance.1", &["alpha"]);
    assert!(access.allows_program("alpha"));
    assert!(!access.allows_program("beta"));
    let foreign_access = issue(&foreign, "lua.process.app", "freya.instance.1", &["alpha"]);

    expect_code(
        adapter.run(
            &foreign_access,
            expect_ok(ProcessRequest::new("alpha", ["ok"]), "request"),
            None,
        ),
        ProcessErrorCode::AccessDenied,
        "foreign adapter authority",
    );
    assert_eq!(runner.calls(), 0);
    expect_code(
        adapter.issue_access("lua.process.app", "freya.instance.1", &[]),
        ProcessErrorCode::InvalidRequest,
        "empty approved program set",
    );
    expect_code(
        adapter.issue_access("lua.process.app", "freya.instance.1", &["missing"]),
        ProcessErrorCode::ExecutableDenied,
        "unknown program at issuance",
    );
    expect_code(
        adapter.run(
            &access,
            expect_ok(ProcessRequest::new("beta", ["ok"]), "beta request"),
            None,
        ),
        ProcessErrorCode::ExecutableDenied,
        "program not approved by this access",
    );
    expect_code(
        adapter.run(
            &access,
            expect_ok(
                ProcessRequest::new("alpha", ["1", "2", "3"]),
                "too many args",
            ),
            None,
        ),
        ProcessErrorCode::ArgumentDenied,
        "argument count limit",
    );
    expect_code(
        adapter.run(
            &access,
            expect_ok(
                ProcessRequest::new("alpha", ["1234", "12"]),
                "too many bytes",
            ),
            None,
        ),
        ProcessErrorCode::ArgumentDenied,
        "argument byte limit",
    );
    expect_code(
        adapter.run(
            &access,
            expect_ok(
                expect_ok(ProcessRequest::new("alpha", ["ok"]), "request")
                    .with_timeout(Duration::from_millis(201)),
                "overlong timeout",
            ),
            None,
        ),
        ProcessErrorCode::InvalidRequest,
        "timeout above configured maximum",
    );
    expect_code(
        adapter.run(
            &access,
            expect_ok(ProcessRequest::new("alpha", ["ok"]), "request")
                .with_sandbox(ProcessSandbox::OsIsolation),
            None,
        ),
        ProcessErrorCode::SandboxUnavailable,
        "OS sandbox requirement",
    );
    assert_eq!(
        runner.calls(),
        0,
        "every denial must happen before the runner is called"
    );

    let token = Cancellation::new();
    let output = expect_ok(
        adapter.run(
            &access,
            expect_ok(ProcessRequest::new("alpha", ["ab"]), "valid request"),
            Some(&token),
        ),
        "valid process run",
    );
    assert_eq!(output.stdout(), b"ok");
    assert_eq!(output.stderr(), b"err");
    assert_eq!(output.exit_code(), Some(0));
    assert!(output.is_success());
    assert_eq!(output.into_parts().0, b"ok".to_vec());
    assert_eq!(runner.calls(), 1);
    let plans = runner.plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].executable, current_exe());
    assert_eq!(plans[0].args, vec!["ab"]);
    assert_eq!(plans[0].working_directory, std::env::temp_dir());
    assert_eq!(
        plans[0].environment.get(HELPER_ENV).map(String::as_str),
        Some("print")
    );
    assert_eq!(plans[0].stdout_limit, 8);
    assert_eq!(plans[0].stderr_limit, 8);
    assert_eq!(plans[0].timeout, Duration::from_millis(100));
    assert!(plans[0].cancellation_present);

    assert!(adapter.revoke_access(&access));
    assert!(!adapter.revoke_access(&access));
    assert!(!adapter.revoke_access(&foreign_access));
    expect_code(
        adapter.run(
            &access,
            expect_ok(ProcessRequest::new("alpha", ["ab"]), "request"),
            None,
        ),
        ProcessErrorCode::Revoked,
        "revoked access",
    );
    assert_eq!(runner.calls(), 1);

    let second = issue(&adapter, "lua.process.app", "freya.instance.1", &["alpha"]);
    let sibling = issue(&adapter, "lua.process.app", "freya.instance.2", &["alpha"]);
    assert_eq!(
        expect_ok(
            adapter.stop_instance("lua.process.app", "freya.instance.1"),
            "stop instance",
        ),
        1
    );
    assert_eq!(
        expect_ok(
            adapter.stop_instance("lua.process.app", "freya.instance.1"),
            "repeat stop",
        ),
        0
    );
    expect_code(
        adapter.run(
            &second,
            expect_ok(ProcessRequest::new("alpha", ["ab"]), "request"),
            None,
        ),
        ProcessErrorCode::Revoked,
        "stopped instance access",
    );
    expect_code(
        adapter.issue_access("lua.process.app", "freya.instance.1", &["alpha"]),
        ProcessErrorCode::Revoked,
        "stopped identity cannot regain process authority",
    );
    expect_ok(
        adapter.run(
            &sibling,
            expect_ok(ProcessRequest::new("alpha", ["ab"]), "request"),
            None,
        ),
        "other instance keeps its process authority",
    );
    assert_eq!(runner.calls(), 2);

    let oversize_runner = Arc::new(RecordingRunner::output(ProcessOutput::new(
        vec![b'x'; 9],
        Vec::new(),
        Some(0),
        true,
    )));
    let oversize_adapter = expect_ok(
        ProcessAdapter::with_runner(
            build_policy(limits, &["alpha"], &[(HELPER_ENV, "print")]),
            oversize_runner as Arc<dyn ProcessRunner>,
        ),
        "oversize process adapter",
    );
    let oversize_access = issue(
        &oversize_adapter,
        "lua.process.app",
        "freya.instance.1",
        &["alpha"],
    );
    expect_code(
        oversize_adapter.run(
            &oversize_access,
            expect_ok(ProcessRequest::new("alpha", ["ok"]), "request"),
            None,
        ),
        ProcessErrorCode::OutputLimitExceeded,
        "runner output beyond adapter quota",
    );
}

#[test]
fn sandbox_boundary_is_reported_honestly_and_os_isolation_fails_closed() {
    let runner = Arc::new(RecordingRunner::output(ProcessOutput::new(
        Vec::new(),
        Vec::new(),
        Some(0),
        true,
    )));
    let adapter = expect_ok(
        ProcessAdapter::with_runner(
            build_policy(
                ProcessLimits::default(),
                &["helper"],
                &[(HELPER_ENV, "print")],
            ),
            Arc::clone(&runner) as Arc<dyn ProcessRunner>,
        ),
        "process adapter",
    );
    assert_eq!(adapter.enforced_sandbox(), ProcessSandbox::HostPolicyOnly);
    assert!(!adapter.enforces_os_isolation());
    assert!(adapter.supports_sandbox(ProcessSandbox::HostPolicyOnly));
    assert!(!adapter.supports_sandbox(ProcessSandbox::OsIsolation));
    let debug = format!("{adapter:?}");
    assert!(debug.contains("HostPolicyOnly"), "{debug}");
    assert!(debug.contains("enforces_os_isolation: false"), "{debug}");
    assert_eq!(adapter.policy().allowed_programs(), vec!["helper"]);

    let access = issue(&adapter, "lua.process.app", "freya.instance.1", &["helper"]);
    expect_code(
        adapter.run(
            &access,
            helper_request().with_sandbox(ProcessSandbox::OsIsolation),
            None,
        ),
        ProcessErrorCode::SandboxUnavailable,
        "OS sandbox request",
    );
    assert_eq!(
        runner.calls(),
        0,
        "an unavailable OS sandbox must reject before running unconfined"
    );
}

#[test]
fn revocation_and_cancellation_observed_after_the_runner_fails_closed() {
    let policy = build_policy(
        ProcessLimits::default(),
        &["helper"],
        &[(HELPER_ENV, "print")],
    );
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let runner = Arc::new(BlockingRunner::new(entered_tx, release_rx));
    let adapter = Arc::new(expect_ok(
        ProcessAdapter::with_runner(policy.clone(), runner as Arc<dyn ProcessRunner>),
        "blocking process adapter",
    ));
    let access = issue(
        adapter.as_ref(),
        "lua.process.app",
        "freya.instance.1",
        &["helper"],
    );
    let worker = {
        let adapter = Arc::clone(&adapter);
        let access = access.clone();
        thread::spawn(move || {
            adapter.run(
                &access,
                expect_ok(ProcessRequest::new("helper", ["--exact"]), "request"),
                None,
            )
        })
    };
    match entered_rx.recv() {
        Ok(()) => {}
        Err(_) => panic!("blocking runner was not entered"),
    }
    assert!(adapter.revoke_access(&access));
    let _ = release_tx.send(());
    let error = expect_code(
        join(worker),
        ProcessErrorCode::Revoked,
        "revocation observed after runner completion",
    );
    assert!(error.message().contains("revoked"), "{error}");

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let runner = Arc::new(BlockingRunner::new(entered_tx, release_rx));
    let adapter = expect_ok(
        ProcessAdapter::with_runner(policy, runner as Arc<dyn ProcessRunner>),
        "blocking cancellation adapter",
    );
    let access = issue(&adapter, "lua.process.app", "freya.instance.1", &["helper"]);
    let token = Cancellation::new();
    let worker = {
        let token = token.clone();
        thread::spawn(move || {
            adapter.run(
                &access,
                expect_ok(ProcessRequest::new("helper", ["--exact"]), "request"),
                Some(&token),
            )
        })
    };
    match entered_rx.recv() {
        Ok(()) => {}
        Err(_) => panic!("blocking runner was not entered"),
    }
    token.cancel();
    let _ = release_tx.send(());
    expect_code(
        join(worker),
        ProcessErrorCode::Cancelled,
        "cancellation observed after runner completion",
    );
}

#[test]
fn command_runner_captures_bounded_output_and_exit_status() {
    let policy = helper_policy("print");
    let adapter = expect_ok(ProcessAdapter::new(policy), "helper command adapter");
    let access = issue(&adapter, "lua.process.app", "freya.instance.1", &["helper"]);
    let output = expect_ok(
        adapter.run(&access, helper_request(), None),
        "command helper stdout/stderr capture",
    );
    assert!(output.is_success());
    assert_eq!(output.exit_code(), Some(0));
    let stdout = String::from_utf8_lossy(output.stdout());
    let stderr = String::from_utf8_lossy(output.stderr());
    assert!(stdout.contains("helper-stdout"), "stdout: {stdout}");
    assert!(stderr.contains("helper-stderr"), "stderr: {stderr}");

    let failing = expect_ok(
        ProcessAdapter::new(helper_policy("fail")),
        "failing helper command adapter",
    );
    let failing_access = issue(&failing, "lua.process.app", "freya.instance.1", &["helper"]);
    let failed = expect_ok(
        failing.run(&failing_access, helper_request(), None),
        "command helper non-zero exit",
    );
    assert!(!failed.is_success());
    assert_eq!(failed.exit_code(), Some(3));
    let failed_stdout = String::from_utf8_lossy(failed.stdout());
    assert!(
        failed_stdout.contains("helper-failing-stdout"),
        "stdout: {failed_stdout}"
    );
}

#[test]
fn command_runner_enforces_output_quotas_for_stdout_and_stderr() {
    let limits = expect_ok(
        ProcessLimits::new(
            8,
            128,
            1024,
            1024,
            Duration::from_millis(500),
            Duration::from_secs(2),
        ),
        "quota limits",
    );
    let stdout_adapter = expect_ok(
        ProcessAdapter::new(build_policy(limits, &["helper"], &[(HELPER_ENV, "flood")])),
        "stdout quota adapter",
    );
    let stdout_access = issue(
        &stdout_adapter,
        "lua.process.app",
        "freya.instance.1",
        &["helper"],
    );
    let timeout_request = expect_ok(
        helper_request().with_timeout(Duration::from_secs(2)),
        "quota request timeout",
    );
    let error = expect_code(
        stdout_adapter.run(&stdout_access, timeout_request, None),
        ProcessErrorCode::OutputLimitExceeded,
        "stdout quota exceeded",
    );
    assert!(error.message().contains("stdout"), "{error}");

    let stderr_adapter = expect_ok(
        ProcessAdapter::new(build_policy(
            limits,
            &["helper"],
            &[(HELPER_ENV, "flood-stderr")],
        )),
        "stderr quota adapter",
    );
    let stderr_access = issue(
        &stderr_adapter,
        "lua.process.app",
        "freya.instance.1",
        &["helper"],
    );
    let timeout_request = expect_ok(
        helper_request().with_timeout(Duration::from_secs(2)),
        "quota request timeout",
    );
    let error = expect_code(
        stderr_adapter.run(&stderr_access, timeout_request, None),
        ProcessErrorCode::OutputLimitExceeded,
        "stderr quota exceeded",
    );
    assert!(error.message().contains("stderr"), "{error}");
}

#[test]
fn command_runner_enforces_deadline_and_cancellation_with_kill_and_reap() {
    let limits = expect_ok(
        ProcessLimits::new(
            8,
            128,
            1024,
            1024,
            Duration::from_secs(10),
            Duration::from_secs(10),
        ),
        "slow process limits",
    );
    let timeout_policy = build_policy(limits, &["helper"], &[(HELPER_ENV, "sleep-pid")]);
    let timeout_adapter = expect_ok(ProcessAdapter::new(timeout_policy), "timeout adapter");
    let timeout_access = issue(
        &timeout_adapter,
        "lua.process.app",
        "freya.instance.1",
        &["helper"],
    );
    let timed_request = expect_ok(
        helper_request().with_timeout(Duration::from_millis(200)),
        "short timeout request",
    );
    let started = Instant::now();
    let timeout_error = expect_code(
        timeout_adapter.run(&timeout_access, timed_request, None),
        ProcessErrorCode::Timeout,
        "process deadline",
    );
    assert!(
        timeout_error.message().contains("deadline"),
        "{timeout_error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a timed out process must be terminated promptly"
    );

    let pidfile = std::env::temp_dir().join(format!(
        "freya-process-contract-{}-cancel.pid",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&pidfile);
    let pidfile_text = match pidfile.to_str() {
        Some(value) => value.to_owned(),
        None => panic!("temporary pid file path must be UTF-8"),
    };
    let cancel_policy = build_policy(
        limits,
        &["helper"],
        &[
            (HELPER_ENV, "sleep-pid"),
            (PIDFILE_ENV, pidfile_text.as_str()),
        ],
    );
    let cancel_adapter = Arc::new(expect_ok(
        ProcessAdapter::new(cancel_policy),
        "cancel adapter",
    ));
    let cancel_access = issue(
        cancel_adapter.as_ref(),
        "lua.process.app",
        "freya.instance.1",
        &["helper"],
    );
    let token = Cancellation::new();
    let worker = {
        let adapter = Arc::clone(&cancel_adapter);
        let token = token.clone();
        thread::spawn(move || adapter.run(&cancel_access, helper_request(), Some(&token)))
    };
    let mut started_child = false;
    for _ in 0..500 {
        if pidfile.exists() {
            started_child = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if !started_child {
        token.cancel();
        let _ = join(worker);
        panic!("the helper process did not start before cancellation");
    }
    let cancelled_at = Instant::now();
    token.cancel();
    let cancel_error = expect_code(
        join(worker),
        ProcessErrorCode::Cancelled,
        "process cancellation",
    );
    assert!(
        cancel_error.message().contains("cancelled"),
        "{cancel_error}"
    );
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(5),
        "a cancelled process must be terminated promptly"
    );
    let _ = std::fs::remove_file(&pidfile);
}

#[test]
fn command_runner_reports_spawn_failures_structurally() {
    let missing = std::env::temp_dir().join(format!(
        "freya-process-contract-missing-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&missing);
    let policy = expect_ok(
        expect_ok(ProcessPolicy::new(ProcessLimits::default()), "policy")
            .with_executable("missing", &missing),
        "missing executable policy",
    );
    let policy = expect_ok(
        policy.with_working_directory(std::env::temp_dir()),
        "working directory",
    );
    let adapter = expect_ok(ProcessAdapter::new(policy), "missing executable adapter");
    let access = issue(
        &adapter,
        "lua.process.app",
        "freya.instance.1",
        &["missing"],
    );
    let error = expect_code(
        adapter.run(
            &access,
            expect_ok(
                ProcessRequest::new("missing", Vec::<String>::new()),
                "request",
            ),
            None,
        ),
        ProcessErrorCode::SpawnFailed,
        "missing executable spawn failure",
    );
    assert!(!error.message().is_empty());
}

#[test]
fn concurrent_runs_and_revocation_are_safe() {
    let runner = Arc::new(RecordingRunner::output(ProcessOutput::new(
        b"safe".to_vec(),
        Vec::new(),
        Some(0),
        true,
    )));
    let adapter = Arc::new(expect_ok(
        ProcessAdapter::with_runner(
            build_policy(
                ProcessLimits::default(),
                &["alpha"],
                &[(HELPER_ENV, "print")],
            ),
            Arc::clone(&runner) as Arc<dyn ProcessRunner>,
        ),
        "concurrent process adapter",
    ));
    let access = issue(
        adapter.as_ref(),
        "lua.process.app",
        "freya.instance.1",
        &["alpha"],
    );
    let request = expect_ok(ProcessRequest::new("alpha", ["ok"]), "request");
    let workers = 8;
    let barrier = Arc::new(Barrier::new(workers + 1));
    let mut handles = Vec::new();
    for _ in 0..workers {
        let adapter = Arc::clone(&adapter);
        let access = access.clone();
        let request = request.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let _arrived = barrier.wait();
            adapter.run(&access, request, None)
        }));
    }
    let revoker = {
        let adapter = Arc::clone(&adapter);
        let access = access.clone();
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let _arrived = barrier.wait();
            adapter.revoke_access(&access)
        })
    };
    for handle in handles {
        match join(handle) {
            Ok(output) => assert_eq!(output.stdout(), b"safe"),
            Err(error) => assert_eq!(error.code(), ProcessErrorCode::Revoked),
        }
    }
    assert!(join(revoker));
    expect_code(
        adapter.run(&access, request, None),
        ProcessErrorCode::Revoked,
        "run after concurrent revocation",
    );
}
