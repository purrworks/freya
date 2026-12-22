//! Contract tests for the host-issued sandbox capability adapter.
//!
//! These tests drive the public `freya-capabilities::sandbox` API from outside
//! the crate with deterministic recording enforcers. They assert closed policy
//! and path validation, exact authority and resource confinement, fail-closed
//! missing and weaker enforcement rejection before execution, structured
//! backend error preservation, cancellation and post-operation revocation, and
//! idempotent terminal revocation hooks. No real process or OS sandbox is
//! started.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use freya_capabilities::{
    NetworkHost, SandboxAccess, SandboxAdapter, SandboxBackend, SandboxEnforcement,
    SandboxEnforcer, SandboxError, SandboxErrorCode, SandboxLimits, SandboxOutput, SandboxPath,
    SandboxPlan, SandboxPolicy, SandboxRequest, SandboxScope, SandboxVersion,
};
use freya_kernel::Cancellation;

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
    result: Result<T, SandboxError>,
    code: SandboxErrorCode,
    context: &str,
) -> SandboxError {
    let error = expect_err(result, context);
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(
        !error.message().is_empty(),
        "{context}: empty error message"
    );
    error
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn join<T>(handle: JoinHandle<T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(_) => panic!("sandbox worker thread panicked"),
    }
}

fn host(value: &str) -> NetworkHost {
    expect_ok(NetworkHost::new(value), "valid network host")
}

fn path(value: PathBuf) -> SandboxPath {
    expect_ok(SandboxPath::new(value), "valid sandbox path")
}

fn temp() -> PathBuf {
    std::env::temp_dir()
}

fn executable_path() -> PathBuf {
    temp().join("freya-sandbox-contract-helper")
}

fn working_directory() -> PathBuf {
    temp().join("freya-sandbox-contract-work")
}

fn read_path() -> SandboxPath {
    path(temp().join("freya-sandbox-contract-read"))
}

fn write_path() -> SandboxPath {
    path(temp().join("freya-sandbox-contract-write"))
}

fn other_read_path() -> SandboxPath {
    path(temp().join("freya-sandbox-contract-other-read"))
}

fn other_write_path() -> SandboxPath {
    path(temp().join("freya-sandbox-contract-other-write"))
}

fn main_host() -> NetworkHost {
    host("api.example.com")
}

fn other_host() -> NetworkHost {
    host("other.example.com")
}

fn base_policy() -> SandboxPolicy {
    base_policy_with_limits(SandboxLimits::default())
}

fn base_policy_with_limits(limits: SandboxLimits) -> SandboxPolicy {
    let policy = expect_ok(SandboxPolicy::new(limits), "sandbox policy");
    let policy = expect_ok(
        policy.with_executable("helper", executable_path()),
        "sandbox executable",
    );
    let policy = expect_ok(
        policy.with_working_directory(working_directory()),
        "sandbox working directory",
    );
    let policy = expect_ok(policy.with_read_scope(read_path()), "sandbox read scope");
    let policy = expect_ok(policy.with_write_scope(write_path()), "sandbox write scope");
    let policy = expect_ok(
        policy.with_network_host(main_host()),
        "sandbox network host",
    );
    expect_ok(
        policy.with_environment("FREYA_SANDBOX_MODE", "contract-secret"),
        "sandbox environment",
    )
}

fn base_scope() -> SandboxScope {
    let scope = expect_ok(SandboxScope::new(["helper"]), "sandbox scope");
    let scope = expect_ok(scope.with_read_scope(read_path()), "scope read scope");
    let scope = expect_ok(scope.with_write_scope(write_path()), "scope write scope");
    expect_ok(scope.with_network_host(main_host()), "scope network host")
}

fn issue(adapter: &SandboxAdapter, app_id: &str, instance_id: &str) -> SandboxAccess {
    expect_ok(
        adapter.issue_access(app_id, instance_id, &base_scope()),
        "issue sandbox access",
    )
}

fn os_isolation_request() -> SandboxRequest {
    let request = expect_ok(SandboxRequest::new("helper", ["arg"]), "sandbox request");
    let request = expect_ok(request.with_read_scope(read_path()), "request read scope");
    let request = expect_ok(
        request.with_write_scope(write_path()),
        "request write scope",
    );
    expect_ok(
        request.with_network_host(main_host()),
        "request network host",
    )
}

fn host_policy_request() -> SandboxRequest {
    os_isolation_request().with_enforcement(SandboxEnforcement::HostPolicyOnly)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedPlan {
    version: SandboxVersion,
    executable: PathBuf,
    args: Vec<String>,
    working_directory: PathBuf,
    environment: BTreeMap<String, String>,
    read_scopes: Vec<SandboxPath>,
    write_scopes: Vec<SandboxPath>,
    network_hosts: Vec<NetworkHost>,
    stdout_limit: usize,
    stderr_limit: usize,
    timeout: Duration,
    enforced_enforcement: SandboxEnforcement,
    cancellation_present: bool,
}

struct RecordingEnforcer {
    enforcement: SandboxEnforcement,
    calls: AtomicUsize,
    plans: Mutex<Vec<RecordedPlan>>,
    result: Mutex<Option<Result<SandboxOutput, SandboxError>>>,
    on_execute: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl RecordingEnforcer {
    fn new(enforcement: SandboxEnforcement) -> Self {
        Self {
            enforcement,
            calls: AtomicUsize::new(0),
            plans: Mutex::new(Vec::new()),
            result: Mutex::new(None),
            on_execute: Mutex::new(None),
        }
    }

    fn with_output(self, output: SandboxOutput) -> Self {
        *lock(&self.result) = Some(Ok(output));
        self
    }

    fn with_error(self, error: SandboxError) -> Self {
        *lock(&self.result) = Some(Err(error));
        self
    }

    fn on_execute(self, action: impl FnOnce() + Send + 'static) -> Self {
        *lock(&self.on_execute) = Some(Box::new(action));
        self
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn plans(&self) -> Vec<RecordedPlan> {
        lock(&self.plans).clone()
    }
}

impl SandboxEnforcer for RecordingEnforcer {
    fn enforced_enforcement(&self) -> SandboxEnforcement {
        self.enforcement
    }

    fn execute(&self, plan: &SandboxPlan) -> Result<SandboxOutput, SandboxError> {
        let _ = self.calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.plans).push(RecordedPlan {
            version: plan.version(),
            executable: plan.executable().to_path_buf(),
            args: plan.args().to_vec(),
            working_directory: plan.working_directory().to_path_buf(),
            environment: plan.environment().clone(),
            read_scopes: plan.read_scopes().to_vec(),
            write_scopes: plan.write_scopes().to_vec(),
            network_hosts: plan.network_hosts().to_vec(),
            stdout_limit: plan.stdout_limit(),
            stderr_limit: plan.stderr_limit(),
            timeout: plan.timeout(),
            enforced_enforcement: plan.enforced_enforcement(),
            cancellation_present: plan.cancellation().is_some(),
        });
        if let Some(action) = lock(&self.on_execute).take() {
            action();
        }
        match lock(&self.result).take() {
            Some(result) => result,
            None => Ok(SandboxOutput::new(
                b"ok".to_vec(),
                b"err".to_vec(),
                Some(0),
                true,
            )),
        }
    }
}

fn adapter_with_enforcer(enforcer: Arc<RecordingEnforcer>) -> SandboxAdapter {
    expect_ok(
        SandboxAdapter::with_enforcer(base_policy(), enforcer as Arc<dyn SandboxEnforcer>),
        "sandbox adapter",
    )
}

struct DefaultBoundaryEnforcer {
    calls: AtomicUsize,
}

impl SandboxEnforcer for DefaultBoundaryEnforcer {
    fn execute(&self, _plan: &SandboxPlan) -> Result<SandboxOutput, SandboxError> {
        let _ = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(SandboxOutput::new(Vec::new(), Vec::new(), Some(0), true))
    }
}

#[test]
fn error_codes_have_stable_sandbox_spellings_and_enforcement_ordering() {
    let spellings = [
        (SandboxErrorCode::InvalidConfig, "SANDBOX_INVALID_CONFIG"),
        (
            SandboxErrorCode::InvalidIdentity,
            "SANDBOX_INVALID_IDENTITY",
        ),
        (SandboxErrorCode::InvalidRequest, "SANDBOX_INVALID_REQUEST"),
        (SandboxErrorCode::InvalidPath, "SANDBOX_INVALID_PATH"),
        (SandboxErrorCode::ArgumentDenied, "SANDBOX_ARGUMENT_DENIED"),
        (SandboxErrorCode::AccessDenied, "SANDBOX_ACCESS_DENIED"),
        (SandboxErrorCode::Revoked, "SANDBOX_REVOKED"),
        (SandboxErrorCode::ProgramDenied, "SANDBOX_PROGRAM_DENIED"),
        (SandboxErrorCode::PathDenied, "SANDBOX_PATH_DENIED"),
        (SandboxErrorCode::HostDenied, "SANDBOX_HOST_DENIED"),
        (SandboxErrorCode::SandboxUnavailable, "SANDBOX_UNAVAILABLE"),
        (
            SandboxErrorCode::EnforcementUnsupported,
            "SANDBOX_ENFORCEMENT_UNSUPPORTED",
        ),
        (
            SandboxErrorCode::OutputLimitExceeded,
            "SANDBOX_OUTPUT_LIMIT_EXCEEDED",
        ),
        (SandboxErrorCode::Timeout, "SANDBOX_TIMEOUT"),
        (SandboxErrorCode::Cancelled, "SANDBOX_CANCELLED"),
        (
            SandboxErrorCode::ExecutionFailed,
            "SANDBOX_EXECUTION_FAILED",
        ),
        (SandboxErrorCode::Unavailable, "SANDBOX_ADAPTER_UNAVAILABLE"),
    ];
    for (code, spelling) in spellings {
        assert!(spelling.starts_with("SANDBOX_"));
        assert_eq!(code.as_str(), spelling);
        assert_eq!(code.to_string(), spelling);
    }

    let error = SandboxError::new(
        SandboxErrorCode::EnforcementUnsupported,
        "the backend guarantees only host policy",
    );
    assert_eq!(error.code(), SandboxErrorCode::EnforcementUnsupported);
    assert_eq!(error.message(), "the backend guarantees only host policy");
    assert_eq!(
        error.to_string(),
        "[SANDBOX_ENFORCEMENT_UNSUPPORTED] the backend guarantees only host policy"
    );
    let _: &dyn std::error::Error = &error;

    assert_eq!(SandboxVersion::CURRENT.as_str(), "sandbox/v1");
    assert_eq!(SandboxVersion::CURRENT.to_string(), "sandbox/v1");
    assert_eq!(
        SandboxEnforcement::HostPolicyOnly.as_str(),
        "host_policy_only"
    );
    assert_eq!(SandboxEnforcement::OsIsolation.as_str(), "os_isolation");
    assert!(SandboxEnforcement::HostPolicyOnly.guarantees(SandboxEnforcement::HostPolicyOnly));
    assert!(!SandboxEnforcement::HostPolicyOnly.guarantees(SandboxEnforcement::OsIsolation));
    assert!(!SandboxEnforcement::HostPolicyOnly.requires_os_isolation());
    assert!(SandboxEnforcement::OsIsolation.guarantees(SandboxEnforcement::HostPolicyOnly));
    assert!(SandboxEnforcement::OsIsolation.guarantees(SandboxEnforcement::OsIsolation));
    assert!(SandboxEnforcement::OsIsolation.requires_os_isolation());
}

#[test]
fn policy_configuration_rejects_unusable_limits_duplicates_oversized_and_unsafe_paths() {
    let limits = SandboxLimits::default();
    assert_eq!(limits.max_arguments(), SandboxLimits::DEFAULT_MAX_ARGUMENTS);
    assert_eq!(
        limits.max_argument_bytes(),
        SandboxLimits::DEFAULT_MAX_ARGUMENT_BYTES
    );
    assert_eq!(
        limits.max_stdout_bytes(),
        SandboxLimits::DEFAULT_MAX_STDOUT_BYTES
    );
    assert_eq!(
        limits.max_stderr_bytes(),
        SandboxLimits::DEFAULT_MAX_STDERR_BYTES
    );
    assert_eq!(limits.default_timeout(), SandboxLimits::DEFAULT_TIMEOUT);
    assert_eq!(limits.max_timeout(), SandboxLimits::DEFAULT_MAX_TIMEOUT);

    expect_code(
        SandboxLimits::new(0, 1, 1, 1, Duration::from_secs(1), Duration::from_secs(2)),
        SandboxErrorCode::InvalidConfig,
        "zero argument limit",
    );
    expect_code(
        SandboxLimits::new(1, 0, 1, 1, Duration::from_secs(1), Duration::from_secs(2)),
        SandboxErrorCode::InvalidConfig,
        "zero argument byte limit",
    );
    expect_code(
        SandboxLimits::new(1, 1, 0, 1, Duration::from_secs(1), Duration::from_secs(2)),
        SandboxErrorCode::InvalidConfig,
        "zero stdout limit",
    );
    expect_code(
        SandboxLimits::new(1, 1, 1, 0, Duration::from_secs(1), Duration::from_secs(2)),
        SandboxErrorCode::InvalidConfig,
        "zero stderr limit",
    );
    expect_code(
        SandboxLimits::new(1, 1, 1, 1, Duration::ZERO, Duration::from_secs(2)),
        SandboxErrorCode::InvalidConfig,
        "zero default timeout",
    );
    expect_code(
        SandboxLimits::new(1, 1, 1, 1, Duration::from_secs(1), Duration::ZERO),
        SandboxErrorCode::InvalidConfig,
        "zero maximum timeout",
    );
    expect_code(
        SandboxLimits::new(1, 1, 1, 1, Duration::from_secs(3), Duration::from_secs(2)),
        SandboxErrorCode::InvalidConfig,
        "default timeout above maximum",
    );
    let _ = expect_ok(
        SandboxLimits::new(
            2,
            4,
            8,
            8,
            Duration::from_millis(10),
            Duration::from_millis(20),
        ),
        "valid sandbox limits",
    );

    let empty = expect_ok(SandboxPolicy::new(limits), "empty sandbox policy");
    assert_eq!(empty.version(), SandboxVersion::CURRENT);
    assert_eq!(empty.limits(), &limits);
    assert!(empty.allowed_programs().is_empty());
    assert!(empty.working_directory().is_none());
    assert!(empty.read_scopes().is_empty());
    assert!(empty.write_scopes().is_empty());
    assert!(empty.network_hosts().is_empty());
    expect_code(
        SandboxAdapter::new(empty),
        SandboxErrorCode::InvalidConfig,
        "incomplete policy with no executable or working directory",
    );

    let only_executable = expect_ok(
        SandboxPolicy::new(limits)
            .and_then(|policy| policy.with_executable("helper", executable_path())),
        "policy with executable",
    );
    expect_code(
        SandboxAdapter::new(only_executable),
        SandboxErrorCode::InvalidConfig,
        "incomplete policy with no working directory",
    );

    let policy = expect_ok(SandboxPolicy::new(limits), "policy");
    expect_code(
        policy
            .clone()
            .with_executable("Bad Name", executable_path()),
        SandboxErrorCode::InvalidConfig,
        "invalid program key",
    );
    expect_code(
        policy.clone().with_executable("helper", "relative/helper"),
        SandboxErrorCode::InvalidConfig,
        "relative executable path",
    );
    expect_code(
        policy
            .clone()
            .with_executable("helper", temp().join("..").join("escape")),
        SandboxErrorCode::InvalidConfig,
        "traversal executable path",
    );
    expect_code(
        policy
            .clone()
            .with_executable("helper", std::path::MAIN_SEPARATOR.to_string()),
        SandboxErrorCode::InvalidConfig,
        "root executable path",
    );
    expect_code(
        policy
            .clone()
            .with_executable("helper", temp().join("*.bin")),
        SandboxErrorCode::InvalidConfig,
        "wildcard executable path",
    );
    let duplicate = expect_ok(
        policy.clone().with_executable("helper", executable_path()),
        "first executable",
    );
    expect_code(
        duplicate
            .clone()
            .with_executable("helper", executable_path()),
        SandboxErrorCode::InvalidConfig,
        "duplicate executable",
    );
    expect_code(
        policy.clone().with_working_directory("relative/work"),
        SandboxErrorCode::InvalidConfig,
        "relative working directory",
    );
    expect_code(
        policy
            .clone()
            .with_working_directory(temp().join("..").join("work")),
        SandboxErrorCode::InvalidConfig,
        "traversal working directory",
    );
    expect_code(
        policy
            .clone()
            .with_working_directory(std::path::MAIN_SEPARATOR.to_string()),
        SandboxErrorCode::InvalidConfig,
        "root working directory",
    );
    expect_code(
        policy.clone().with_environment("1BAD", "value"),
        SandboxErrorCode::InvalidConfig,
        "invalid environment name",
    );
    expect_code(
        policy.clone().with_environment("BAD-NAME", "value"),
        SandboxErrorCode::InvalidConfig,
        "dash in environment name",
    );
    expect_code(
        policy.clone().with_environment("GOOD_NAME", "bad\nvalue"),
        SandboxErrorCode::InvalidConfig,
        "control byte in environment value",
    );
    let with_env = expect_ok(
        policy.clone().with_environment("GOOD_NAME", "value"),
        "environment variable",
    );
    expect_code(
        with_env.with_environment("GOOD_NAME", "other"),
        SandboxErrorCode::InvalidConfig,
        "duplicate environment variable",
    );
    let scoped = base_policy();
    expect_code(
        scoped.clone().with_read_scope(read_path()),
        SandboxErrorCode::InvalidConfig,
        "duplicate read scope",
    );
    expect_code(
        scoped.clone().with_write_scope(write_path()),
        SandboxErrorCode::InvalidConfig,
        "duplicate write scope",
    );
    expect_code(
        scoped.with_network_host(main_host()),
        SandboxErrorCode::InvalidConfig,
        "duplicate network host",
    );

    let mut many_programs = expect_ok(SandboxPolicy::new(limits), "program limit policy");
    for index in 0..SandboxPolicy::MAX_PROGRAMS {
        many_programs = expect_ok(
            many_programs.with_executable(format!("p{index}"), executable_path()),
            "fill program limit",
        );
    }
    expect_code(
        many_programs.with_executable("overflow", executable_path()),
        SandboxErrorCode::InvalidConfig,
        "program allowlist above limit",
    );

    let mut many_reads = expect_ok(SandboxPolicy::new(limits), "read limit policy");
    for index in 0..SandboxPolicy::MAX_READ_SCOPES {
        many_reads = expect_ok(
            many_reads.with_read_scope(path(temp().join(format!("freya-sandbox-read-{index}")))),
            "fill read scope limit",
        );
    }
    expect_code(
        many_reads.with_read_scope(path(temp().join("freya-sandbox-read-overflow"))),
        SandboxErrorCode::InvalidConfig,
        "read scope allowlist above limit",
    );

    let mut many_writes = expect_ok(SandboxPolicy::new(limits), "write limit policy");
    for index in 0..SandboxPolicy::MAX_WRITE_SCOPES {
        many_writes = expect_ok(
            many_writes.with_write_scope(path(temp().join(format!("freya-sandbox-write-{index}")))),
            "fill write scope limit",
        );
    }
    expect_code(
        many_writes.with_write_scope(path(temp().join("freya-sandbox-write-overflow"))),
        SandboxErrorCode::InvalidConfig,
        "write scope allowlist above limit",
    );

    let mut many_hosts = expect_ok(SandboxPolicy::new(limits), "host limit policy");
    for index in 0..SandboxPolicy::MAX_NETWORK_HOSTS {
        many_hosts = expect_ok(
            many_hosts.with_network_host(host(&format!("host{index}.example.com"))),
            "fill network host limit",
        );
    }
    expect_code(
        many_hosts.with_network_host(host("host-overflow.example.com")),
        SandboxErrorCode::InvalidConfig,
        "network host allowlist above limit",
    );

    let mut many_envs = expect_ok(SandboxPolicy::new(limits), "environment limit policy");
    for index in 0..SandboxPolicy::MAX_ENVIRONMENT_VARIABLES {
        many_envs = expect_ok(
            many_envs.with_environment(format!("VAR_{index}"), "value"),
            "fill environment limit",
        );
    }
    expect_code(
        many_envs.with_environment("VAR_OVERFLOW", "value"),
        SandboxErrorCode::InvalidConfig,
        "environment variable limit above maximum",
    );

    let complete = base_policy();
    assert_eq!(complete.version(), SandboxVersion::CURRENT);
    assert_eq!(complete.allowed_programs(), vec!["helper"]);
    assert_eq!(
        complete.working_directory(),
        Some(working_directory().as_path())
    );
    assert_eq!(complete.read_scopes(), &[read_path()]);
    assert_eq!(complete.write_scopes(), &[write_path()]);
    assert_eq!(complete.network_hosts(), &[main_host()]);
    let debug_policy = format!("{complete:?}");
    assert!(!debug_policy.contains("contract-secret"), "{debug_policy}");
    assert!(debug_policy.contains("environment_variables"));
}

#[test]
fn sandbox_paths_reject_relative_traversal_root_wildcard_control_and_oversize_paths() {
    let valid = read_path();
    assert_eq!(
        valid.as_path(),
        temp().join("freya-sandbox-contract-read").as_path()
    );
    assert_eq!(valid.to_string(), valid.as_str());

    expect_code(
        SandboxPath::new(""),
        SandboxErrorCode::InvalidPath,
        "empty path",
    );
    expect_code(
        SandboxPath::new("relative/path"),
        SandboxErrorCode::InvalidPath,
        "relative path",
    );
    expect_code(
        SandboxPath::new(temp().join("..").join("escape")),
        SandboxErrorCode::InvalidPath,
        "parent traversal path",
    );
    expect_code(
        SandboxPath::new(temp().join(".").join("current")),
        SandboxErrorCode::InvalidPath,
        "current directory path",
    );
    expect_code(
        SandboxPath::new(std::path::MAIN_SEPARATOR.to_string()),
        SandboxErrorCode::InvalidPath,
        "root-only path",
    );
    expect_code(
        SandboxPath::new(temp().join("*.txt")),
        SandboxErrorCode::InvalidPath,
        "wildcard path",
    );
    expect_code(
        SandboxPath::new(temp().join("[abc]")),
        SandboxErrorCode::InvalidPath,
        "character class wildcard path",
    );
    expect_code(
        SandboxPath::new(format!("{}bad\u{1}", temp().display())),
        SandboxErrorCode::InvalidPath,
        "control byte path",
    );
    expect_code(
        SandboxPath::new(format!("{}bad\0", temp().display())),
        SandboxErrorCode::InvalidPath,
        "NUL byte path",
    );
    let overlong = temp().join("a".repeat(SandboxPath::MAX_PATH_BYTES));
    expect_code(
        SandboxPath::new(overlong),
        SandboxErrorCode::InvalidPath,
        "oversized path",
    );
}

#[test]
fn scopes_and_requests_reject_empty_duplicates_unsafe_arguments_and_bounds() {
    expect_code(
        SandboxScope::new(std::iter::empty::<String>()),
        SandboxErrorCode::InvalidRequest,
        "empty scope program set",
    );
    expect_code(
        SandboxScope::new(["../escape"]),
        SandboxErrorCode::InvalidRequest,
        "invalid scope program key",
    );
    expect_code(
        SandboxScope::new(["helper", "helper"]),
        SandboxErrorCode::InvalidRequest,
        "duplicate scope program key",
    );
    let too_many_programs: Vec<String> = (0..=SandboxPolicy::MAX_PROGRAMS)
        .map(|index| format!("p{index}"))
        .collect();
    expect_code(
        SandboxScope::new(too_many_programs),
        SandboxErrorCode::InvalidRequest,
        "oversized scope program set",
    );
    let scope = base_scope();
    expect_code(
        scope.clone().with_read_scope(read_path()),
        SandboxErrorCode::InvalidRequest,
        "duplicate scope read scope",
    );
    expect_code(
        scope.clone().with_write_scope(write_path()),
        SandboxErrorCode::InvalidRequest,
        "duplicate scope write scope",
    );
    expect_code(
        scope.clone().with_network_host(main_host()),
        SandboxErrorCode::InvalidRequest,
        "duplicate scope host",
    );
    let mut scope_many_reads = expect_ok(SandboxScope::new(["helper"]), "scope");
    for index in 0..SandboxPolicy::MAX_READ_SCOPES {
        scope_many_reads = expect_ok(
            scope_many_reads.with_read_scope(path(
                temp().join(format!("freya-sandbox-scope-read-{index}")),
            )),
            "fill scope read limit",
        );
    }
    expect_code(
        scope_many_reads.with_read_scope(path(temp().join("freya-sandbox-scope-read-overflow"))),
        SandboxErrorCode::InvalidRequest,
        "oversized scope read set",
    );
    let mut scope_many_hosts = expect_ok(SandboxScope::new(["helper"]), "scope");
    for index in 0..SandboxPolicy::MAX_NETWORK_HOSTS {
        scope_many_hosts = expect_ok(
            scope_many_hosts.with_network_host(host(&format!("scope{index}.example.com"))),
            "fill scope host limit",
        );
    }
    expect_code(
        scope_many_hosts.with_network_host(host("scope-overflow.example.com")),
        SandboxErrorCode::InvalidRequest,
        "oversized scope host set",
    );

    expect_code(
        SandboxRequest::new("Bad Program", ["arg"]),
        SandboxErrorCode::InvalidRequest,
        "invalid request program key",
    );
    expect_code(
        SandboxRequest::new("helper", ["ok", ""]),
        SandboxErrorCode::ArgumentDenied,
        "empty argument",
    );
    expect_code(
        SandboxRequest::new("helper", ["../etc/passwd"]),
        SandboxErrorCode::ArgumentDenied,
        "parent traversal argument",
    );
    expect_code(
        SandboxRequest::new("helper", ["..\\windows"]),
        SandboxErrorCode::ArgumentDenied,
        "backslash parent traversal argument",
    );
    expect_code(
        SandboxRequest::new("helper", ["bad\narg"]),
        SandboxErrorCode::ArgumentDenied,
        "control byte argument",
    );

    let request = os_isolation_request();
    assert_eq!(
        request.required_enforcement(),
        SandboxEnforcement::OsIsolation,
        "the default sandbox request must fail closed toward OS isolation"
    );
    assert_eq!(
        host_policy_request().required_enforcement(),
        SandboxEnforcement::HostPolicyOnly
    );
    assert_eq!(request.program(), "helper");
    assert_eq!(request.args(), &["arg".to_owned()]);
    assert_eq!(request.read_scopes(), &[read_path()]);
    assert_eq!(request.write_scopes(), &[write_path()]);
    assert_eq!(request.network_hosts(), &[main_host()]);
    assert_eq!(request.timeout(), None);

    let request = os_isolation_request();
    expect_code(
        request.clone().with_read_scope(read_path()),
        SandboxErrorCode::InvalidRequest,
        "duplicate request read scope",
    );
    expect_code(
        request.clone().with_write_scope(write_path()),
        SandboxErrorCode::InvalidRequest,
        "duplicate request write scope",
    );
    expect_code(
        request.clone().with_network_host(main_host()),
        SandboxErrorCode::InvalidRequest,
        "duplicate request host",
    );
    let mut request_many_reads = expect_ok(
        SandboxRequest::new("helper", ["arg"]),
        "request for read limit",
    )
    .with_enforcement(SandboxEnforcement::HostPolicyOnly);
    for index in 0..SandboxPolicy::MAX_READ_SCOPES {
        request_many_reads = expect_ok(
            request_many_reads
                .with_read_scope(path(temp().join(format!("freya-sandbox-req-read-{index}")))),
            "fill request read limit",
        );
    }
    expect_code(
        request_many_reads.with_read_scope(path(temp().join("freya-sandbox-req-read-overflow"))),
        SandboxErrorCode::InvalidRequest,
        "oversized request read set",
    );
    expect_code(
        host_policy_request().with_timeout(Duration::ZERO),
        SandboxErrorCode::InvalidRequest,
        "zero request timeout",
    );
    let timed = expect_ok(
        host_policy_request().with_timeout(Duration::from_millis(50)),
        "positive request timeout",
    );
    assert_eq!(timed.timeout(), Some(Duration::from_millis(50)));
}

#[test]
fn authority_tokens_bind_exact_identity_and_resource_scope_without_widening() {
    let enforcer = Arc::new(RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly));
    let adapter = adapter_with_enforcer(Arc::clone(&enforcer));
    let access = issue(&adapter, "freya.sandbox.app", "freya.instance.1");
    assert_eq!(access.app_id(), "freya.sandbox.app");
    assert_eq!(access.instance_id(), "freya.instance.1");
    assert_eq!(access.approved_programs(), &["helper".to_owned()]);
    assert_eq!(access.read_scopes(), &[read_path()]);
    assert_eq!(access.write_scopes(), &[write_path()]);
    assert_eq!(access.network_hosts(), &[main_host()]);

    assert!(access.allows_program("helper"));
    assert!(!access.allows_program("other"));
    assert!(access.allows_read_scope(&read_path()));
    assert!(!access.allows_read_scope(&other_read_path()));
    assert!(!access.allows_read_scope(&path(read_path().as_path().join("sub"))));
    assert!(!access.allows_read_scope(&path(PathBuf::from(format!(
        "{}-sibling",
        read_path().as_str()
    )))));
    assert!(access.allows_write_scope(&write_path()));
    assert!(!access.allows_write_scope(&other_write_path()));
    assert!(access.allows_host(&main_host()));
    assert!(!access.allows_host(&other_host()));
    assert!(!access.allows_host(&host("sub.api.example.com")));
    for invalid_host in [
        "https://api.example.com",
        "api.example.com:443",
        "api.example.com/path",
        "*.example.com",
        "api.example.com.",
        "UPPER.example.com",
        "api..example.com",
        "api.example.com/../escape",
    ] {
        expect_err(
            NetworkHost::new(invalid_host),
            "invalid sandbox network host representation",
        );
    }

    expect_code(
        adapter.issue_access("Bad App", "freya.instance.1", &base_scope()),
        SandboxErrorCode::InvalidIdentity,
        "invalid app identity",
    );
    expect_code(
        adapter.issue_access("freya.sandbox.app", "Bad Instance", &base_scope()),
        SandboxErrorCode::InvalidIdentity,
        "invalid instance identity",
    );

    let unknown_program_scope = expect_ok(SandboxScope::new(["other"]), "scope");
    expect_code(
        adapter.issue_access(
            "freya.sandbox.app",
            "freya.instance.1",
            &unknown_program_scope,
        ),
        SandboxErrorCode::ProgramDenied,
        "program outside policy allowlist",
    );
    let unknown_read_scope = expect_ok(
        expect_ok(SandboxScope::new(["helper"]), "scope").with_read_scope(other_read_path()),
        "scope read",
    );
    expect_code(
        adapter.issue_access("freya.sandbox.app", "freya.instance.1", &unknown_read_scope),
        SandboxErrorCode::PathDenied,
        "read scope outside policy allowlist",
    );
    let unknown_write_scope = expect_ok(
        expect_ok(SandboxScope::new(["helper"]), "scope").with_write_scope(other_write_path()),
        "scope write",
    );
    expect_code(
        adapter.issue_access(
            "freya.sandbox.app",
            "freya.instance.1",
            &unknown_write_scope,
        ),
        SandboxErrorCode::PathDenied,
        "write scope outside policy allowlist",
    );
    let unknown_host_scope = expect_ok(
        expect_ok(SandboxScope::new(["helper"]), "scope").with_network_host(other_host()),
        "scope host",
    );
    expect_code(
        adapter.issue_access("freya.sandbox.app", "freya.instance.1", &unknown_host_scope),
        SandboxErrorCode::HostDenied,
        "network host outside policy allowlist",
    );
    let subdomain_scope = expect_ok(
        expect_ok(SandboxScope::new(["helper"]), "scope")
            .with_network_host(host("sub.api.example.com")),
        "scope subdomain host",
    );
    expect_code(
        adapter.issue_access("freya.sandbox.app", "freya.instance.1", &subdomain_scope),
        SandboxErrorCode::HostDenied,
        "subdomain host cannot widen an exact host allowlist",
    );
    assert_eq!(enforcer.calls(), 0);
}

#[test]
fn default_enforcer_boundary_does_not_overclaim_os_isolation() {
    let enforcer = Arc::new(DefaultBoundaryEnforcer {
        calls: AtomicUsize::new(0),
    });
    let adapter = expect_ok(
        SandboxAdapter::with_enforcer(
            base_policy(),
            Arc::clone(&enforcer) as Arc<dyn SandboxEnforcer>,
        ),
        "default boundary adapter",
    );
    assert_eq!(
        adapter.enforced_enforcement(),
        Some(SandboxEnforcement::HostPolicyOnly)
    );
    assert!(!adapter.enforces_os_isolation());
    let access = issue(&adapter, "freya.sandbox.app", "freya.instance.1");
    expect_code(
        adapter.execute(&access, os_isolation_request(), None),
        SandboxErrorCode::EnforcementUnsupported,
        "default enforcer boundary refuses OS isolation",
    );
    assert_eq!(enforcer.calls.load(Ordering::SeqCst), 0);
    expect_ok(
        adapter.execute(&access, host_policy_request(), None),
        "explicit host-policy request on default boundary",
    );
    assert_eq!(enforcer.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn missing_or_weaker_enforcement_fails_closed_before_execution() {
    let unconfigured = expect_ok(SandboxAdapter::new(base_policy()), "unconfigured adapter");
    assert!(!unconfigured.has_enforcer());
    assert_eq!(unconfigured.enforced_enforcement(), None);
    assert!(!unconfigured.enforces_os_isolation());
    assert!(!unconfigured.supports_enforcement(SandboxEnforcement::HostPolicyOnly));
    assert!(!unconfigured.supports_enforcement(SandboxEnforcement::OsIsolation));
    let debug_unconfigured = format!("{unconfigured:?}");
    assert!(debug_unconfigured.contains("has_enforcer: false"));
    let unconfigured_access = issue(&unconfigured, "freya.sandbox.app", "freya.instance.1");
    expect_code(
        unconfigured.execute(&unconfigured_access, os_isolation_request(), None),
        SandboxErrorCode::SandboxUnavailable,
        "no enforcer installed for OS-isolated request",
    );
    expect_code(
        unconfigured.execute(&unconfigured_access, host_policy_request(), None),
        SandboxErrorCode::SandboxUnavailable,
        "no enforcer installed for host-policy request",
    );

    let host_enforcer = Arc::new(RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly));
    let host_adapter = adapter_with_enforcer(Arc::clone(&host_enforcer));
    assert!(host_adapter.has_enforcer());
    assert_eq!(
        host_adapter.enforced_enforcement(),
        Some(SandboxEnforcement::HostPolicyOnly)
    );
    assert!(!host_adapter.enforces_os_isolation());
    assert!(host_adapter.supports_enforcement(SandboxEnforcement::HostPolicyOnly));
    assert!(!host_adapter.supports_enforcement(SandboxEnforcement::OsIsolation));
    let access = issue(&host_adapter, "freya.sandbox.app", "freya.instance.1");

    expect_code(
        host_adapter.execute(&access, os_isolation_request(), None),
        SandboxErrorCode::EnforcementUnsupported,
        "default OS-isolation request on host-policy enforcer",
    );
    expect_code(
        host_adapter.execute(
            &access,
            os_isolation_request().with_enforcement(SandboxEnforcement::OsIsolation),
            None,
        ),
        SandboxErrorCode::EnforcementUnsupported,
        "explicit OS-isolation request on host-policy enforcer",
    );
    assert_eq!(
        host_enforcer.calls(),
        0,
        "weaker enforcement must be rejected before the enforcer runs"
    );

    let output = expect_ok(
        host_adapter.execute(&access, host_policy_request(), None),
        "explicit host-policy request",
    );
    assert_eq!(output.stdout(), b"ok");
    assert_eq!(output.stderr(), b"err");
    assert_eq!(output.exit_code(), Some(0));
    assert!(output.is_success());
    assert_eq!(
        output.into_parts(),
        (b"ok".to_vec(), b"err".to_vec(), Some(0), true)
    );
    assert_eq!(host_enforcer.calls(), 1);
    let plans = host_enforcer.plans();
    assert_eq!(plans.len(), 1);
    let plan = &plans[0];
    assert_eq!(plan.version, SandboxVersion::CURRENT);
    assert_eq!(plan.executable, executable_path());
    assert_eq!(plan.args, vec!["arg".to_owned()]);
    assert_eq!(plan.working_directory, working_directory());
    assert_eq!(
        plan.environment
            .get("FREYA_SANDBOX_MODE")
            .map(String::as_str),
        Some("contract-secret")
    );
    assert_eq!(plan.read_scopes, vec![read_path()]);
    assert_eq!(plan.write_scopes, vec![write_path()]);
    assert_eq!(plan.network_hosts, vec![main_host()]);
    assert_eq!(plan.stdout_limit, SandboxLimits::DEFAULT_MAX_STDOUT_BYTES);
    assert_eq!(plan.stderr_limit, SandboxLimits::DEFAULT_MAX_STDERR_BYTES);
    assert_eq!(plan.timeout, SandboxLimits::DEFAULT_TIMEOUT);
    assert_eq!(
        plan.enforced_enforcement,
        SandboxEnforcement::HostPolicyOnly
    );
    assert!(!plan.cancellation_present);

    let token = Cancellation::new();
    let timed = expect_ok(
        host_policy_request().with_timeout(Duration::from_millis(75)),
        "timed host-policy request",
    );
    expect_ok(
        host_adapter.execute(&access, timed, Some(&token)),
        "timed host-policy execution",
    );
    let plans = host_enforcer.plans();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[1].timeout, Duration::from_millis(75));
    assert!(plans[1].cancellation_present);

    let os_enforcer = Arc::new(RecordingEnforcer::new(SandboxEnforcement::OsIsolation));
    let os_adapter = adapter_with_enforcer(Arc::clone(&os_enforcer));
    assert!(os_adapter.enforces_os_isolation());
    assert!(os_adapter.supports_enforcement(SandboxEnforcement::HostPolicyOnly));
    assert!(os_adapter.supports_enforcement(SandboxEnforcement::OsIsolation));
    let os_access = issue(&os_adapter, "freya.sandbox.app", "freya.instance.1");
    expect_ok(
        os_adapter.execute(&os_access, os_isolation_request(), None),
        "OS-isolated request",
    );
    expect_ok(
        os_adapter.execute(&os_access, host_policy_request(), None),
        "host-policy request on OS enforcer",
    );
    let plans = os_enforcer.plans();
    assert_eq!(plans.len(), 2);
    assert_eq!(
        plans[0].enforced_enforcement,
        SandboxEnforcement::OsIsolation
    );
    assert_eq!(
        plans[1].enforced_enforcement,
        SandboxEnforcement::OsIsolation
    );
}

#[test]
fn runtime_scope_argument_timeout_and_output_denials_precede_or_bound_execution() {
    let limits = expect_ok(
        SandboxLimits::new(
            2,
            8,
            4,
            4,
            Duration::from_millis(100),
            Duration::from_millis(200),
        ),
        "bounded sandbox limits",
    );
    let policy = expect_ok(
        base_policy_with_limits(limits).with_executable("beta", executable_path()),
        "policy with beta program",
    );
    let enforcer = Arc::new(RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly));
    let adapter = expect_ok(
        SandboxAdapter::with_enforcer(policy, Arc::clone(&enforcer) as Arc<dyn SandboxEnforcer>),
        "sandbox adapter",
    );
    let access = issue(&adapter, "freya.sandbox.app", "freya.instance.1");

    let beta_request = expect_ok(
        SandboxRequest::new("beta", ["arg"]).and_then(|request| {
            request
                .with_read_scope(read_path())?
                .with_write_scope(write_path())?
                .with_network_host(main_host())
        }),
        "beta request",
    )
    .with_enforcement(SandboxEnforcement::HostPolicyOnly);
    expect_code(
        adapter.execute(&access, beta_request, None),
        SandboxErrorCode::ProgramDenied,
        "program not approved by this access",
    );

    let other_read = host_policy_request();
    let other_read = expect_ok(
        other_read.with_read_scope(other_read_path()),
        "request with unapproved read scope",
    );
    expect_code(
        adapter.execute(&access, other_read, None),
        SandboxErrorCode::PathDenied,
        "read scope not approved by this access",
    );
    let other_write = expect_ok(
        host_policy_request().with_write_scope(other_write_path()),
        "request with unapproved write scope",
    );
    expect_code(
        adapter.execute(&access, other_write, None),
        SandboxErrorCode::PathDenied,
        "write scope not approved by this access",
    );
    let other_host_request = expect_ok(
        host_policy_request().with_network_host(other_host()),
        "request with unapproved host",
    );
    expect_code(
        adapter.execute(&access, other_host_request, None),
        SandboxErrorCode::HostDenied,
        "network host not approved by this access",
    );

    let too_many_args = expect_ok(
        SandboxRequest::new("helper", ["a", "b", "c"]).and_then(|request| {
            request
                .with_read_scope(read_path())?
                .with_write_scope(write_path())?
                .with_network_host(main_host())
        }),
        "too many arguments",
    )
    .with_enforcement(SandboxEnforcement::HostPolicyOnly);
    expect_code(
        adapter.execute(&access, too_many_args, None),
        SandboxErrorCode::ArgumentDenied,
        "argument count limit",
    );

    let too_many_bytes = expect_ok(
        SandboxRequest::new("helper", ["12345", "1234"]).and_then(|request| {
            request
                .with_read_scope(read_path())?
                .with_write_scope(write_path())?
                .with_network_host(main_host())
        }),
        "oversized argument bytes",
    )
    .with_enforcement(SandboxEnforcement::HostPolicyOnly);
    expect_code(
        adapter.execute(&access, too_many_bytes, None),
        SandboxErrorCode::ArgumentDenied,
        "argument byte limit",
    );

    let overlong_timeout = expect_ok(
        host_policy_request().with_timeout(Duration::from_millis(201)),
        "overlong timeout",
    );
    expect_code(
        adapter.execute(&access, overlong_timeout, None),
        SandboxErrorCode::InvalidRequest,
        "timeout above configured maximum",
    );
    assert_eq!(
        enforcer.calls(),
        0,
        "every denial must happen before the enforcer is called"
    );

    let oversize_stdout_enforcer =
        Arc::new(
            RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly)
                .with_output(SandboxOutput::new(vec![b'x'; 5], Vec::new(), Some(0), true)),
        );
    let oversize_stdout_adapter = expect_ok(
        SandboxAdapter::with_enforcer(
            base_policy_with_limits(limits),
            Arc::clone(&oversize_stdout_enforcer) as Arc<dyn SandboxEnforcer>,
        ),
        "oversized stdout adapter",
    );
    let overflow_access = issue(
        &oversize_stdout_adapter,
        "freya.sandbox.app",
        "freya.instance.1",
    );
    expect_code(
        oversize_stdout_adapter.execute(&overflow_access, host_policy_request(), None),
        SandboxErrorCode::OutputLimitExceeded,
        "stdout beyond adapter quota",
    );
    assert_eq!(oversize_stdout_enforcer.calls(), 1);

    let oversize_stderr_enforcer =
        Arc::new(
            RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly)
                .with_output(SandboxOutput::new(Vec::new(), vec![b'y'; 5], Some(0), true)),
        );
    let oversize_stderr_adapter = expect_ok(
        SandboxAdapter::with_enforcer(
            base_policy_with_limits(limits),
            Arc::clone(&oversize_stderr_enforcer) as Arc<dyn SandboxEnforcer>,
        ),
        "oversized stderr adapter",
    );
    let overflow_access = issue(
        &oversize_stderr_adapter,
        "freya.sandbox.app",
        "freya.instance.1",
    );
    expect_code(
        oversize_stderr_adapter.execute(&overflow_access, host_policy_request(), None),
        SandboxErrorCode::OutputLimitExceeded,
        "stderr beyond adapter quota",
    );

    for code in [
        SandboxErrorCode::Timeout,
        SandboxErrorCode::Cancelled,
        SandboxErrorCode::ExecutionFailed,
    ] {
        let failing_enforcer = Arc::new(
            RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly)
                .with_error(SandboxError::new(code, "backend structured failure")),
        );
        let failing_adapter = adapter_with_enforcer(Arc::clone(&failing_enforcer));
        let failing_access = issue(&failing_adapter, "freya.sandbox.app", "freya.instance.1");
        let error = expect_code(
            failing_adapter.execute(&failing_access, host_policy_request(), None),
            code,
            "backend structured failure preservation",
        );
        assert_eq!(error.message(), "backend structured failure");
        assert_eq!(failing_enforcer.calls(), 1);
    }
}

#[test]
fn cancellation_and_post_operation_revocation_fail_closed() {
    let enforcer = Arc::new(RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly));
    let adapter = adapter_with_enforcer(Arc::clone(&enforcer));
    let access = issue(&adapter, "freya.sandbox.app", "freya.instance.1");
    let token = Cancellation::new();
    token.cancel();
    expect_code(
        adapter.execute(&access, host_policy_request(), Some(&token)),
        SandboxErrorCode::Cancelled,
        "pre-cancelled sandbox request",
    );
    assert_eq!(enforcer.calls(), 0);

    let cancel_token = Cancellation::new();
    let cancel_clone = cancel_token.clone();
    let cancelling_enforcer = Arc::new(
        RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly)
            .on_execute(move || cancel_clone.cancel()),
    );
    let cancelling_adapter = adapter_with_enforcer(Arc::clone(&cancelling_enforcer));
    let cancelling_access = issue(&cancelling_adapter, "freya.sandbox.app", "freya.instance.1");
    expect_code(
        cancelling_adapter.execute(
            &cancelling_access,
            host_policy_request(),
            Some(&cancel_token),
        ),
        SandboxErrorCode::Cancelled,
        "cancellation observed after the enforcer completes",
    );
    assert_eq!(cancelling_enforcer.calls(), 1);

    let adapter_slot: Arc<Mutex<Option<Arc<SandboxAdapter>>>> = Arc::new(Mutex::new(None));
    let access_slot: Arc<Mutex<Option<SandboxAccess>>> = Arc::new(Mutex::new(None));
    let slot_adapter = Arc::clone(&adapter_slot);
    let slot_access = Arc::clone(&access_slot);
    let revoking_enforcer = Arc::new(
        RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly).on_execute(move || {
            let adapter = lock(&slot_adapter).clone();
            let access = lock(&slot_access).clone();
            if let (Some(adapter), Some(access)) = (adapter, access) {
                let _ = adapter.revoke_access(&access);
            }
        }),
    );
    let revoking_adapter = Arc::new(expect_ok(
        SandboxAdapter::with_enforcer(
            base_policy(),
            Arc::clone(&revoking_enforcer) as Arc<dyn SandboxEnforcer>,
        ),
        "revoking adapter",
    ));
    *lock(&adapter_slot) = Some(Arc::clone(&revoking_adapter));
    let revoking_access = issue(&revoking_adapter, "freya.sandbox.app", "freya.instance.1");
    *lock(&access_slot) = Some(revoking_access.clone());
    expect_code(
        revoking_adapter.execute(&revoking_access, host_policy_request(), None),
        SandboxErrorCode::Revoked,
        "revocation observed after the enforcer completes",
    );
    assert_eq!(revoking_enforcer.calls(), 1);
}

#[test]
fn revocation_and_stop_instance_hooks_are_idempotent_and_terminal() {
    let enforcer = Arc::new(RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly));
    let adapter = adapter_with_enforcer(Arc::clone(&enforcer));
    let foreign_enforcer = Arc::new(RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly));
    let foreign = adapter_with_enforcer(Arc::clone(&foreign_enforcer));
    let foreign_access = issue(&foreign, "freya.sandbox.app", "freya.instance.foreign");

    let access = issue(&adapter, "freya.sandbox.app", "freya.instance.1");
    let clone = access.clone();
    assert!(!adapter.revoke_access(&foreign_access));
    assert!(adapter.revoke_access(&access));
    assert!(!adapter.revoke_access(&access));
    assert!(!adapter.revoke_access(&clone));
    expect_code(
        adapter.execute(&clone, host_policy_request(), None),
        SandboxErrorCode::Revoked,
        "revoked access clone",
    );
    assert_eq!(enforcer.calls(), 0);
    expect_code(
        adapter.execute(&foreign_access, host_policy_request(), None),
        SandboxErrorCode::AccessDenied,
        "foreign adapter authority",
    );
    assert_eq!(enforcer.calls(), 0);

    let live = issue(&adapter, "freya.sandbox.app", "freya.instance.1");
    let sibling = issue(&adapter, "freya.sandbox.app", "freya.instance.2");
    assert_eq!(
        expect_ok(
            adapter.stop_instance("freya.sandbox.app", "freya.instance.1"),
            "stop instance",
        ),
        1
    );
    assert_eq!(
        expect_ok(
            adapter.stop_instance("freya.sandbox.app", "freya.instance.1"),
            "repeat stop instance",
        ),
        0
    );
    expect_code(
        adapter.execute(&live, host_policy_request(), None),
        SandboxErrorCode::Revoked,
        "stopped instance access",
    );
    expect_code(
        adapter.issue_access("freya.sandbox.app", "freya.instance.1", &base_scope()),
        SandboxErrorCode::Revoked,
        "stopped identity cannot regain sandbox authority",
    );
    expect_code(
        adapter.stop_instance("Bad App", "freya.instance.1"),
        SandboxErrorCode::InvalidIdentity,
        "invalid stop identity",
    );
    expect_ok(
        adapter.execute(&sibling, host_policy_request(), None),
        "sibling instance keeps sandbox authority",
    );
    assert_eq!(enforcer.calls(), 1);
    assert!(!adapter.revoke_access(&foreign_access));
    expect_ok(
        foreign.execute(&foreign_access, host_policy_request(), None),
        "foreign instance authority is unaffected",
    );
    assert_eq!(foreign_enforcer.calls(), 1);
}

#[test]
fn concurrent_execution_and_stop_instance_are_safe() {
    let enforcer = Arc::new(RecordingEnforcer::new(SandboxEnforcement::HostPolicyOnly));
    let adapter = Arc::new(adapter_with_enforcer(Arc::clone(&enforcer)));
    let access = issue(&adapter, "freya.sandbox.app", "freya.instance.1");

    let run_adapter = Arc::clone(&adapter);
    let run_access = access.clone();
    let runner = thread::spawn(move || {
        let mut results = Vec::new();
        for _ in 0..16 {
            results.push(run_adapter.execute(&run_access, host_policy_request(), None));
        }
        results
    });
    let stop_adapter = Arc::clone(&adapter);
    let stopper =
        thread::spawn(move || stop_adapter.stop_instance("freya.sandbox.app", "freya.instance.1"));
    let results = join(runner);
    let stopped = expect_ok(join(stopper), "concurrent stop instance");
    assert!(stopped <= 1);
    for result in results {
        if let Err(error) = result {
            assert_eq!(error.code(), SandboxErrorCode::Revoked);
        }
    }
    expect_code(
        adapter.execute(&access, host_policy_request(), None),
        SandboxErrorCode::Revoked,
        "access is terminal after concurrent stop",
    );
}
