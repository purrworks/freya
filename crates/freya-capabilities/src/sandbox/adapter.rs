//! Configurable sandbox capability adapter over host-issued authority and a
//! replaceable execution enforcer seam.
//!
//! [`SandboxAdapter`] owns host-issued authority records, the host-configured
//! closed [`SandboxPolicy`] and an optional replaceable [`SandboxEnforcer`]
//! execution backend. It carries no Lua, provider, frontend, kernel or runtime
//! type. With no configured enforcer every authorized execution fails closed
//! with [`SandboxErrorCode::SandboxUnavailable`]; no unconfined fallback exists
//! and this crate ships no OS-specific sandbox backend.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_kernel::Cancellation;

use super::access::{validate_identity, SandboxAccess};
use super::backend::SandboxBackend;
use super::enforcement::SandboxEnforcement;
use super::enforcer::SandboxEnforcer;
use super::error::{SandboxError, SandboxErrorCode};
use super::output::SandboxOutput;
use super::plan::SandboxPlan;
use super::policy::SandboxPolicy;
use super::request::SandboxRequest;
use super::scope::SandboxScope;

static NEXT_BACKEND_ID: AtomicU64 = AtomicU64::new(1);

/// Sandbox capability adapter with host-issued authority and a replaceable
/// execution enforcer.
///
/// Host composition creates it with a complete [`SandboxPolicy`], optionally
/// installs a replaceable [`SandboxEnforcer`], issues access only through
/// [`SandboxBackend::issue_access`] after matching `capability/v1` grants are
/// host-approved and calls [`SandboxBackend::stop_instance`] when an app
/// instance stops.
///
/// # Enforced boundary and no-downgrade guarantee
///
/// The adapter enforces the exact app and instance authority, exact program,
/// filesystem scope and network host allowlists, literal argument validation
/// and bounds, output quotas, positive deadlines, cancellation observation and
/// post-operation revocation. It never runs unconfined and never upgrades a
/// backend's declared boundary: `enforced_enforcement()` is `None` without an
/// enforcer and otherwise reports exactly what the configured enforcer
/// guarantees. A request requiring OS isolation on an adapter with no
/// enforcer fails closed with [`SandboxErrorCode::SandboxUnavailable`]; on an
/// enforcer that guarantees only host policy it fails closed with
/// [`SandboxErrorCode::EnforcementUnsupported`] before the enforcer is called.
pub struct SandboxAdapter {
    policy: SandboxPolicy,
    enforcer: Option<Arc<dyn SandboxEnforcer>>,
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
    scope: SandboxScope,
}

#[derive(Clone, Debug)]
enum AccessState {
    Active(AccessRecord),
    Revoked(AccessRecord),
}

impl SandboxAdapter {
    /// Creates a sandbox adapter with a complete policy and no execution
    /// enforcer.
    ///
    /// Every authorized execution fails closed with
    /// [`SandboxErrorCode::SandboxUnavailable`] until host composition installs
    /// a real [`SandboxEnforcer`] through [`SandboxAdapter::with_enforcer`].
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] when the policy has no
    /// allowlisted executable, no fixed working directory or unusable limits.
    pub fn new(policy: SandboxPolicy) -> Result<Self, SandboxError> {
        policy.limits().validate()?;
        policy.validate_complete()?;
        Ok(Self {
            policy,
            enforcer: None,
            backend_id: NEXT_BACKEND_ID.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(Inner::new()),
        })
    }

    /// Creates a sandbox adapter with a complete policy and a replaceable
    /// execution enforcer.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] when the policy has no
    /// allowlisted executable, no fixed working directory or unusable limits.
    pub fn with_enforcer(
        policy: SandboxPolicy,
        enforcer: Arc<dyn SandboxEnforcer>,
    ) -> Result<Self, SandboxError> {
        let mut adapter = Self::new(policy)?;
        adapter.enforcer = Some(enforcer);
        Ok(adapter)
    }

    /// Returns the configured host sandbox policy.
    pub fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }

    /// Returns whether an execution enforcer backend is configured.
    pub fn has_enforcer(&self) -> bool {
        self.enforcer.is_some()
    }

    /// Returns the confinement boundary the configured enforcer structurally
    /// guarantees, or `None` when no enforcer is configured.
    pub fn enforced_enforcement(&self) -> Option<SandboxEnforcement> {
        self.enforcer
            .as_deref()
            .map(SandboxEnforcer::enforced_enforcement)
    }

    /// Returns whether this adapter enforces OS sandbox isolation.
    ///
    /// `true` only when a configured enforcer structurally guarantees
    /// [`SandboxEnforcement::OsIsolation`]. An adapter without an enforcer or
    /// with a host-policy-only enforcer always returns `false`.
    pub fn enforces_os_isolation(&self) -> bool {
        matches!(
            self.enforced_enforcement(),
            Some(SandboxEnforcement::OsIsolation)
        )
    }

    /// Returns whether this adapter can guarantee `required` enforcement.
    ///
    /// Requires a configured enforcer whose declared boundary is at least as
    /// strong as `required`; an adapter without an enforcer guarantees no
    /// execution boundary at all.
    pub fn supports_enforcement(&self, required: SandboxEnforcement) -> bool {
        self.enforced_enforcement()
            .is_some_and(|actual| actual.guarantees(required))
    }

    fn authorize(
        &self,
        inner: &Inner,
        access: &SandboxAccess,
    ) -> Result<AccessRecord, SandboxError> {
        if access.backend_id() != self.backend_id {
            return Err(access_denied(
                "the sandbox access was not issued by this sandbox adapter",
            ));
        }
        let state = inner.accesses.get(&access.access_id()).ok_or_else(|| {
            access_denied("the sandbox access is unknown or was not issued by this adapter")
        })?;
        let record = match state {
            AccessState::Active(record) => record,
            AccessState::Revoked(_) => {
                return Err(revoked(
                    "the sandbox access has been revoked or its instance stopped",
                ));
            }
        };
        if record.app_id != access.app_id()
            || record.instance_id != access.instance_id()
            || &record.scope != access.scope()
        {
            return Err(access_denied(
                "the sandbox access does not match the authority issued by this adapter",
            ));
        }
        Ok(record.clone())
    }
}

impl SandboxBackend for SandboxAdapter {
    fn enforced_enforcement(&self) -> Option<SandboxEnforcement> {
        self.enforcer
            .as_deref()
            .map(SandboxEnforcer::enforced_enforcement)
    }

    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        scope: &SandboxScope,
    ) -> Result<SandboxAccess, SandboxError> {
        validate_identity(app_id, instance_id)?;
        for program in scope.programs() {
            if !self.policy.allows_program(program) {
                return Err(program_denied(format!(
                    "sandbox program `{program}` is not in the host-configured executable allowlist"
                )));
            }
        }
        for path in scope.read_scopes() {
            if !self.policy.allows_read_scope(path) {
                return Err(path_denied(format!(
                    "sandbox read scope `{path}` is not in the host-configured read allowlist"
                )));
            }
        }
        for path in scope.write_scopes() {
            if !self.policy.allows_write_scope(path) {
                return Err(path_denied(format!(
                    "sandbox write scope `{path}` is not in the host-configured write allowlist"
                )));
            }
        }
        for host in scope.network_hosts() {
            if !self.policy.allows_network_host(host) {
                return Err(host_denied(format!(
                    "sandbox network host `{host}` is not in the host-configured network allowlist"
                )));
            }
        }
        let mut inner = lock(&self.inner);
        if inner
            .stopped_instances
            .contains(&(app_id.to_owned(), instance_id.to_owned()))
        {
            return Err(revoked(
                "the app instance has stopped and cannot receive a new sandbox access",
            ));
        }
        let record = AccessRecord {
            app_id: app_id.to_owned(),
            instance_id: instance_id.to_owned(),
            scope: scope.clone(),
        };
        let access_id = inner
            .next_access
            .checked_add(1)
            .ok_or_else(|| unavailable("the sandbox access identity space is exhausted"))?;
        inner.next_access = access_id;
        let _previous = inner
            .accesses
            .insert(access_id, AccessState::Active(record));
        Ok(SandboxAccess::new(
            self.backend_id,
            access_id,
            app_id.to_owned(),
            instance_id.to_owned(),
            scope.clone(),
        ))
    }

    fn revoke_access(&self, access: &SandboxAccess) -> bool {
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
                    && &record.scope == access.scope() =>
            {
                record.clone()
            }
            AccessState::Active(_) | AccessState::Revoked(_) => return false,
        };
        *state = AccessState::Revoked(record);
        true
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, SandboxError> {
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

    fn execute(
        &self,
        access: &SandboxAccess,
        request: SandboxRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<SandboxOutput, SandboxError> {
        let record = {
            let inner = lock(&self.inner);
            self.authorize(&inner, access)?
        };
        if !record
            .scope
            .programs()
            .iter()
            .any(|program| program == request.program())
        {
            return Err(program_denied(format!(
                "sandbox program `{}` is not approved by this access",
                request.program()
            )));
        }
        let Some(executable) = self.policy.program_path(request.program()) else {
            return Err(program_denied(format!(
                "sandbox program `{}` is not in the host-configured executable allowlist",
                request.program()
            )));
        };
        for scope in request.read_scopes() {
            if !self.policy.allows_read_scope(scope)
                || record.scope.read_scopes().binary_search(scope).is_err()
            {
                return Err(path_denied(format!(
                    "sandbox read scope `{scope}` is not approved by this access"
                )));
            }
        }
        for scope in request.write_scopes() {
            if !self.policy.allows_write_scope(scope)
                || record.scope.write_scopes().binary_search(scope).is_err()
            {
                return Err(path_denied(format!(
                    "sandbox write scope `{scope}` is not approved by this access"
                )));
            }
        }
        for host in request.network_hosts() {
            if !self.policy.allows_network_host(host)
                || record.scope.network_hosts().binary_search(host).is_err()
            {
                return Err(host_denied(format!(
                    "sandbox network host `{host}` is not approved by this access"
                )));
            }
        }
        let limits = self.policy.limits();
        let timeout = request.timeout().unwrap_or(limits.default_timeout());
        if timeout.is_zero() {
            return Err(SandboxError::new(
                SandboxErrorCode::InvalidRequest,
                "a sandbox timeout of zero refuses every call",
            ));
        }
        if timeout > limits.max_timeout() {
            return Err(SandboxError::new(
                SandboxErrorCode::InvalidRequest,
                format!(
                    "sandbox timeout {:?} exceeds the configured maximum {:?}",
                    timeout,
                    limits.max_timeout()
                ),
            ));
        }
        if request.args().len() > limits.max_arguments() {
            return Err(argument_denied(format!(
                "sandbox argument count exceeds the {} argument limit",
                limits.max_arguments()
            )));
        }
        let mut argument_bytes = 0usize;
        for arg in request.args() {
            argument_bytes = argument_bytes
                .checked_add(arg.len())
                .ok_or_else(|| argument_denied("sandbox argument size arithmetic overflowed"))?;
            if argument_bytes > limits.max_argument_bytes() {
                return Err(argument_denied(format!(
                    "sandbox arguments exceed the {} byte limit",
                    limits.max_argument_bytes()
                )));
            }
        }
        let Some(enforcer) = self.enforcer.as_deref() else {
            return Err(SandboxError::new(
                SandboxErrorCode::SandboxUnavailable,
                "no sandbox execution enforcer is configured; the request fails closed instead of running unconfined",
            ));
        };
        let enforced = enforcer.enforced_enforcement();
        if !enforced.guarantees(request.required_enforcement()) {
            return Err(SandboxError::new(
                SandboxErrorCode::EnforcementUnsupported,
                format!(
                    "sandbox request requires {} enforcement but the configured enforcer guarantees only {}",
                    request.required_enforcement(),
                    enforced
                ),
            ));
        }
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(cancelled(
                "the sandbox operation was cancelled before it started",
            ));
        }
        let Some(working_directory) = self.policy.working_directory() else {
            return Err(SandboxError::new(
                SandboxErrorCode::InvalidConfig,
                "the sandbox policy has no fixed working directory",
            ));
        };
        let plan = SandboxPlan::new(
            &self.policy,
            &request,
            executable.to_path_buf(),
            working_directory.to_path_buf(),
            timeout,
            enforced,
            cancellation.cloned(),
        );
        let output = enforcer.execute(&plan)?;
        {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
        }
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(cancelled("the sandbox operation was cancelled"));
        }
        if output.stdout().len() > limits.max_stdout_bytes()
            || output.stderr().len() > limits.max_stderr_bytes()
        {
            return Err(SandboxError::new(
                SandboxErrorCode::OutputLimitExceeded,
                "the sandbox enforcer returned output beyond the configured stdout or stderr quota",
            ));
        }
        Ok(output)
    }
}

impl fmt::Debug for SandboxAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SandboxAdapter")
            .field("policy", &self.policy)
            .field("has_enforcer", &self.has_enforcer())
            .field("enforced_enforcement", &self.enforced_enforcement())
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

fn access_denied(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::AccessDenied, message)
}

fn revoked(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::Revoked, message)
}

fn program_denied(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::ProgramDenied, message)
}

fn path_denied(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::PathDenied, message)
}

fn host_denied(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::HostDenied, message)
}

fn argument_denied(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::ArgumentDenied, message)
}

fn cancelled(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::Cancelled, message)
}

fn unavailable(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::Unavailable, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::limits::SandboxLimits;
    use crate::sandbox::path::SandboxPath;

    fn ok<T>(result: Result<T, SandboxError>, context: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{context}: {error}"),
        }
    }

    fn policy() -> SandboxPolicy {
        let temp = std::env::temp_dir();
        let policy = ok(
            SandboxPolicy::new(SandboxLimits::default()),
            "policy limits",
        );
        let policy = ok(
            policy.with_executable("helper", temp.join("freya-sandbox-forged-helper")),
            "executable",
        );
        let policy = ok(
            policy.with_working_directory(temp.join("freya-sandbox-forged-work")),
            "working directory",
        );
        let read = ok(
            SandboxPath::new(temp.join("freya-sandbox-forged-read")),
            "read scope",
        );
        ok(policy.with_read_scope(read), "policy read scope")
    }

    fn issue(adapter: &SandboxAdapter) -> SandboxAccess {
        let temp = std::env::temp_dir();
        let scope = ok(SandboxScope::new(["helper"]), "scope");
        let read = ok(
            SandboxPath::new(temp.join("freya-sandbox-forged-read")),
            "read scope",
        );
        let scope = ok(scope.with_read_scope(read), "scope read scope");
        ok(
            adapter.issue_access("freya.sandbox.app", "freya.instance.1", &scope),
            "issue sandbox access",
        )
    }

    fn request() -> SandboxRequest {
        let temp = std::env::temp_dir();
        let read = ok(
            SandboxPath::new(temp.join("freya-sandbox-forged-read")),
            "read scope",
        );
        ok(
            ok(
                SandboxRequest::new("helper", std::iter::empty::<String>()),
                "request",
            )
            .with_read_scope(read),
            "request read scope",
        )
    }

    #[test]
    fn forged_tokens_with_matching_or_mismatched_records_are_denied() {
        let adapter = ok(SandboxAdapter::new(policy()), "adapter");
        let access = issue(&adapter);
        let unknown = SandboxAccess::new(
            access.backend_id(),
            999_999,
            access.app_id().to_owned(),
            access.instance_id().to_owned(),
            access.scope().clone(),
        );
        let error = match adapter.execute(&unknown, request(), None) {
            Ok(_) => panic!("expected forged access denial"),
            Err(error) => error,
        };
        assert_eq!(error.code(), SandboxErrorCode::AccessDenied);
        assert!(!adapter.revoke_access(&unknown));

        let mismatched_subject = SandboxAccess::new(
            access.backend_id(),
            access.access_id(),
            "freya.sandbox.other".to_owned(),
            access.instance_id().to_owned(),
            access.scope().clone(),
        );
        let error = match adapter.execute(&mismatched_subject, request(), None) {
            Ok(_) => panic!("expected mismatched subject denial"),
            Err(error) => error,
        };
        assert_eq!(error.code(), SandboxErrorCode::AccessDenied);
        assert!(!adapter.revoke_access(&mismatched_subject));

        let widened = SandboxAccess::new(
            access.backend_id(),
            access.access_id(),
            access.app_id().to_owned(),
            access.instance_id().to_owned(),
            ok(SandboxScope::new(["helper", "other"]), "widened scope"),
        );
        let error = match adapter.execute(&widened, request(), None) {
            Ok(_) => panic!("expected widened authority denial"),
            Err(error) => error,
        };
        assert_eq!(error.code(), SandboxErrorCode::AccessDenied);
        assert!(!adapter.revoke_access(&widened));
    }
}
