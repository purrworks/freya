//! Configurable process capability adapter over a replaceable runner seam.
//!
//! [`ProcessAdapter`] owns host-issued authority records, the host-configured
//! closed executable allowlist and the replaceable [`ProcessRunner`] backend.
//! The default runner uses `std::process::Command` with bounded output capture,
//! deadline and cancellation kill/reap behaviour. The adapter enforces the
//! documented host-policy boundary only and fails closed when a caller
//! requests OS sandbox isolation instead of running unconfined.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_kernel::Cancellation;

use super::access::{validate_identity, ProcessAccess};
use super::backend::ProcessBackend;
use super::command::CommandProcessRunner;
use super::error::{ProcessError, ProcessErrorCode};
use super::plan::ProcessPlan;
use super::policy::ProcessPolicy;
use super::request::{ProcessOutput, ProcessRequest, ProcessSandbox};
use super::runner::ProcessRunner;

static NEXT_BACKEND_ID: AtomicU64 = AtomicU64::new(1);

/// Process capability adapter with host-issued authority and a replaceable
/// runner.
///
/// The adapter carries no Lua, provider, frontend, kernel or runtime type. Host
/// composition creates it with a complete [`ProcessPolicy`], optionally
/// installs a replaceable [`ProcessRunner`], issues access only through
/// [`ProcessBackend::issue_access`] after host capability authorization and
/// calls [`ProcessBackend::stop_instance`] when an app instance stops.
///
/// # Enforced boundary
///
/// The adapter enforces the exact app and instance authority, a closed
/// host-configured executable allowlist keyed by program name, a fixed host
/// working directory, a cleared host-owned child environment, literal argument
/// validation and bounds, stdout/stderr byte quotas, a positive deadline,
/// cancellation and deterministic direct-child termination and reaping. It
/// does **not** enforce OS process, filesystem, network, CPU or memory
/// isolation, and it cannot contain descendants spawned by the direct child.
/// [`ProcessAdapter::enforced_sandbox`] reports
/// [`ProcessSandbox::HostPolicyOnly`] and
/// [`ProcessAdapter::enforces_os_isolation`] returns `false`; a request that
/// asks for [`ProcessSandbox::OsIsolation`] fails closed with
/// [`ProcessErrorCode::SandboxUnavailable`].
pub struct ProcessAdapter {
    policy: ProcessPolicy,
    runner: Arc<dyn ProcessRunner>,
    backend_id: u64,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    next_access: u64,
    accesses: BTreeMap<u64, AccessState>,
    stopped_instances: BTreeSet<(String, String)>,
}

impl Inner {
    fn new() -> Self {
        Self {
            next_access: 0,
            accesses: BTreeMap::new(),
            stopped_instances: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AccessRecord {
    app_id: String,
    instance_id: String,
    approved_programs: Vec<String>,
}

#[derive(Clone, Debug)]
enum AccessState {
    Active(AccessRecord),
    Revoked(AccessRecord),
}

impl ProcessAdapter {
    /// Creates a process adapter with a complete policy and the default
    /// bounded `std::process::Command` runner.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidConfig`] when the policy has no
    /// allowlisted executable, no fixed working directory or unusable limits.
    pub fn new(policy: ProcessPolicy) -> Result<Self, ProcessError> {
        Self::with_runner(policy, Arc::new(CommandProcessRunner::new()))
    }

    /// Creates a process adapter with a complete policy and a replaceable
    /// runner backend.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidConfig`] when the policy has no
    /// allowlisted executable, no fixed working directory or unusable limits.
    pub fn with_runner(
        policy: ProcessPolicy,
        runner: Arc<dyn ProcessRunner>,
    ) -> Result<Self, ProcessError> {
        policy.limits().validate()?;
        policy.validate_complete()?;
        Ok(Self {
            policy,
            runner,
            backend_id: NEXT_BACKEND_ID.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(Inner::new()),
        })
    }

    /// Returns the configured host process policy.
    pub fn policy(&self) -> &ProcessPolicy {
        &self.policy
    }

    /// Returns the sandbox boundary this adapter actually enforces.
    ///
    /// It is always [`ProcessSandbox::HostPolicyOnly`]; this adapter never
    /// claims OS sandbox isolation.
    pub const fn enforced_sandbox(&self) -> ProcessSandbox {
        ProcessSandbox::HostPolicyOnly
    }

    /// Returns whether this adapter enforces OS sandbox isolation.
    ///
    /// Always `false`; callers requiring OS isolation must fail closed rather
    /// than treat a host-policy process boundary as a sandbox.
    pub const fn enforces_os_isolation(&self) -> bool {
        false
    }

    /// Returns whether `sandbox` is a boundary this adapter can guarantee.
    pub const fn supports_sandbox(&self, sandbox: ProcessSandbox) -> bool {
        matches!(sandbox, ProcessSandbox::HostPolicyOnly)
    }

    fn authorize(
        &self,
        inner: &Inner,
        access: &ProcessAccess,
    ) -> Result<AccessRecord, ProcessError> {
        if access.backend_id() != self.backend_id {
            return Err(access_denied(
                "the process access was not issued by this process adapter",
            ));
        }
        let state = inner.accesses.get(&access.access_id()).ok_or_else(|| {
            access_denied("the process access is unknown or was not issued by this adapter")
        })?;
        let record = match state {
            AccessState::Active(record) => record,
            AccessState::Revoked(_) => {
                return Err(revoked(
                    "the process access has been revoked or its instance stopped",
                ));
            }
        };
        if record.app_id != access.app_id()
            || record.instance_id != access.instance_id()
            || record.approved_programs.as_slice() != access.approved_programs()
        {
            return Err(access_denied(
                "the process access does not match the authority issued by this adapter",
            ));
        }
        Ok(record.clone())
    }
}

impl ProcessBackend for ProcessAdapter {
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_programs: &[&str],
    ) -> Result<ProcessAccess, ProcessError> {
        validate_identity(app_id, instance_id)?;
        if approved_programs.is_empty() {
            return Err(ProcessError::new(
                ProcessErrorCode::InvalidRequest,
                "a process access requires at least one approved program key",
            ));
        }
        let mut programs = BTreeSet::new();
        for program in approved_programs {
            if self.policy.program_path(program).is_none() {
                return Err(executable_denied(format!(
                    "process program `{program}` is not in the host-configured executable allowlist"
                )));
            }
            let _inserted = programs.insert((*program).to_owned());
        }
        let approved_programs: Vec<String> = programs.into_iter().collect();
        let mut inner = lock(&self.inner);
        if inner
            .stopped_instances
            .contains(&(app_id.to_owned(), instance_id.to_owned()))
        {
            return Err(revoked(
                "the app instance has stopped and cannot receive a new process access",
            ));
        }
        let record = AccessRecord {
            app_id: app_id.to_owned(),
            instance_id: instance_id.to_owned(),
            approved_programs: approved_programs.clone(),
        };
        let access_id = inner
            .next_access
            .checked_add(1)
            .ok_or_else(|| unavailable("the process access identity space is exhausted"))?;
        inner.next_access = access_id;
        let _previous = inner
            .accesses
            .insert(access_id, AccessState::Active(record));
        Ok(ProcessAccess::new(
            self.backend_id,
            access_id,
            app_id.to_owned(),
            instance_id.to_owned(),
            approved_programs,
        ))
    }

    fn revoke_access(&self, access: &ProcessAccess) -> bool {
        if access.backend_id() != self.backend_id {
            return false;
        }
        let mut inner = lock(&self.inner);
        let Some(state) = inner.accesses.get_mut(&access.access_id()) else {
            return false;
        };
        let record = match state {
            AccessState::Active(record)
                if record.app_id == access.app_id()
                    && record.instance_id == access.instance_id()
                    && record.approved_programs.as_slice() == access.approved_programs() =>
            {
                record.clone()
            }
            AccessState::Active(_) | AccessState::Revoked(_) => return false,
        };
        *state = AccessState::Revoked(record);
        true
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, ProcessError> {
        validate_identity(app_id, instance_id)?;
        let mut inner = lock(&self.inner);
        let _inserted = inner
            .stopped_instances
            .insert((app_id.to_owned(), instance_id.to_owned()));
        let mut revoked_count = 0usize;
        for state in inner.accesses.values_mut() {
            let matches = match state {
                AccessState::Active(record) => {
                    record.app_id == app_id && record.instance_id == instance_id
                }
                AccessState::Revoked(_) => false,
            };
            if matches {
                let record = match state {
                    AccessState::Active(record) => record.clone(),
                    AccessState::Revoked(record) => record.clone(),
                };
                *state = AccessState::Revoked(record);
                revoked_count += 1;
            }
        }
        Ok(revoked_count)
    }

    fn run(
        &self,
        access: &ProcessAccess,
        request: ProcessRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<ProcessOutput, ProcessError> {
        let record = {
            let inner = lock(&self.inner);
            self.authorize(&inner, access)?
        };
        let limits = self.policy.limits();
        let timeout = request.timeout().unwrap_or(limits.default_timeout());
        if timeout.is_zero() {
            return Err(ProcessError::new(
                ProcessErrorCode::InvalidRequest,
                "a process timeout of zero refuses every call",
            ));
        }
        if timeout > limits.max_timeout() {
            return Err(ProcessError::new(
                ProcessErrorCode::InvalidRequest,
                format!(
                    "process timeout {:?} exceeds the configured maximum {:?}",
                    timeout,
                    limits.max_timeout()
                ),
            ));
        }
        if !record
            .approved_programs
            .iter()
            .any(|program| program == request.program())
        {
            return Err(executable_denied(format!(
                "process program `{}` is not approved by this access",
                request.program()
            )));
        }
        let Some(executable) = self.policy.program_path(request.program()) else {
            return Err(executable_denied(format!(
                "process program `{}` is not in the host-configured executable allowlist",
                request.program()
            )));
        };
        if request.args().len() > limits.max_arguments() {
            return Err(argument_denied(format!(
                "process argument count exceeds the {} argument limit",
                limits.max_arguments()
            )));
        }
        let mut argument_bytes = 0usize;
        for arg in request.args() {
            argument_bytes = argument_bytes
                .checked_add(arg.len())
                .ok_or_else(|| argument_denied("process argument size arithmetic overflowed"))?;
            if argument_bytes > limits.max_argument_bytes() {
                return Err(argument_denied(format!(
                    "process arguments exceed the {} byte limit",
                    limits.max_argument_bytes()
                )));
            }
        }
        if request.sandbox() == ProcessSandbox::OsIsolation {
            return Err(ProcessError::new(
                ProcessErrorCode::SandboxUnavailable,
                "OS sandbox isolation was requested but this process adapter enforces only the host-policy executable, environment, quota, deadline and reaping boundary",
            ));
        }
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(cancelled("the process was cancelled before it started"));
        }
        let Some(working_directory) = self.policy.working_directory() else {
            return Err(ProcessError::new(
                ProcessErrorCode::InvalidConfig,
                "the process policy has no fixed working directory",
            ));
        };
        let plan = ProcessPlan::new(
            executable.to_path_buf(),
            request.args().to_vec(),
            working_directory.to_path_buf(),
            self.policy.environment().clone(),
            limits,
            timeout,
            cancellation.cloned(),
        );
        let output = self.runner.run(&plan)?;
        {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
        }
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(cancelled("the process was cancelled"));
        }
        if output.stdout().len() > limits.max_stdout_bytes()
            || output.stderr().len() > limits.max_stderr_bytes()
        {
            return Err(ProcessError::new(
                ProcessErrorCode::OutputLimitExceeded,
                "the process runner returned output beyond the configured stdout or stderr quota",
            ));
        }
        Ok(output)
    }
}

impl fmt::Debug for ProcessAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessAdapter")
            .field("policy", &self.policy)
            .field("enforced_sandbox", &self.enforced_sandbox())
            .field("enforces_os_isolation", &self.enforces_os_isolation())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn access_denied(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::AccessDenied, message)
}

fn revoked(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::Revoked, message)
}

fn executable_denied(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::ExecutableDenied, message)
}

fn argument_denied(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::ArgumentDenied, message)
}

fn cancelled(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::Cancelled, message)
}

fn unavailable(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::Unavailable, message)
}
