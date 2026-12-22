//! Runtime-owned process authority over the replaceable process adapter.
//!
//! [`ProcessAuthority`] holds the host-configured [`ProcessBackend`] and a
//! short-lived synchronous issuance cache keyed by the exact live capability
//! subject and exact program key. The cache never grants authority: the runtime
//! resolves the live caller subject, validates the closed process request and
//! checks the Host Capability Broker for `CapabilityRequest::Process` before
//! every process run, and the callback passed to
//! [`ProcessAuthority::begin_call`] rechecks that decision while the issuance
//! lock is held so a concurrent revocation cannot leave a stale access behind.
//! Each issued [`ProcessAccess`] is scoped to exactly the one requested
//! program key; the host backend policy still maps that key to its fixed
//! executable allowlist and rejects an unlisted program. Issued access tokens,
//! executable paths, working directories, environment values and runners stay
//! in Rust and never reach Lua.
//!
//! Every revocation helper removes matching cached accesses and matching active
//! call cancellation tokens under the same synchronous lock, revokes each
//! removed token with [`ProcessBackend::revoke_access`] and cancels each active
//! call token before releasing authority. An instance stop additionally calls
//! [`ProcessBackend::stop_instance`] with the runtime-resolved app package and
//! instance identities, permanently tombstoning that instance in this
//! authority. No backend run or Lua callback runs while the lock is held; the
//! synchronous blocking `run` call executes on the runtime host executor's
//! blocking pool after issuance returns.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_capabilities::{ProcessAccess, ProcessBackend, ProcessError, ProcessErrorCode};
use freya_kernel::{Cancellation, PluginId, ScopeId};

use crate::capability::CapabilitySubject;
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;

pub(crate) struct ProcessAuthority {
    backend: Option<Arc<dyn ProcessBackend>>,
    state: Arc<Mutex<ProcessAuthorityState>>,
}

struct ProcessAuthorityState {
    issued: BTreeMap<(CapabilitySubject, String), ProcessAccess>,
    active: BTreeMap<u64, ActiveProcessCall>,
    next_call: u64,
    stopped_instances: BTreeSet<(String, String)>,
}

struct ActiveProcessCall {
    subject: CapabilitySubject,
    cancellation: Cancellation,
}

/// One in-flight process run registered with the authority.
///
/// Dropping the call guard removes its active-call registration. While it is
/// alive, revocation and instance stop cancel its kernel cancellation token so
/// the backend and runner terminate and reap the direct child promptly instead
/// of running to completion after authority was removed.
pub(crate) struct ProcessActiveCall {
    state: Arc<Mutex<ProcessAuthorityState>>,
    id: u64,
    cancellation: Cancellation,
}

impl ProcessActiveCall {
    /// Returns the kernel cancellation token passed to the process backend.
    pub(crate) fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }
}

impl Drop for ProcessActiveCall {
    fn drop(&mut self) {
        let _removed = lock(&self.state).active.remove(&self.id);
    }
}

impl ProcessAuthority {
    /// Creates an authority over an optional host-configured process backend.
    pub(crate) fn new(backend: Option<Arc<dyn ProcessBackend>>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(ProcessAuthorityState {
                issued: BTreeMap::new(),
                active: BTreeMap::new(),
                next_call: 0,
                stopped_instances: BTreeSet::new(),
            })),
        }
    }

    /// Returns the configured process backend or a fail-closed unavailable
    /// error.
    pub(crate) fn backend(&self) -> Result<Arc<dyn ProcessBackend>, RuntimeError> {
        self.backend.clone().ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::ProcessUnavailable,
                "[PROCESS_UNAVAILABLE] the runtime has no configured process backend",
            )
        })
    }

    /// Issues or reuses the program-scoped access for one exact subject and
    /// exact program key, and registers one active call cancellation token.
    ///
    /// `authorize` runs while the issuance lock is held and rechecks the Host
    /// Capability Broker decision for this exact call, so a revocation that
    /// completed before the lock was acquired rejects before any backend
    /// issuance. A revocation that needs to run while issuance holds the lock
    /// waits, observes both the inserted access and active call, revokes the
    /// access and cancels the call token. Issuance calls the synchronous
    /// backend without any await while holding the lock.
    pub(crate) fn begin_call(
        &self,
        subject: &CapabilitySubject,
        program: &str,
        authorize: impl FnOnce() -> Result<(), RuntimeError>,
    ) -> Result<(ProcessAccess, ProcessActiveCall), RuntimeError> {
        let backend = self.backend()?;
        let mut state = lock(&self.state);
        let instance_key = (
            subject.app_id().as_str().to_owned(),
            subject.instance_id().as_str().to_owned(),
        );
        if state.stopped_instances.contains(&instance_key) {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ProcessRejected,
                "[PROCESS_REVOKED] the app instance has stopped and cannot receive process access",
            ));
        }
        authorize()?;
        let key = (subject.clone(), program.to_owned());
        let access = match state.issued.get(&key) {
            Some(access) => access.clone(),
            None => {
                let access = backend
                    .issue_access(
                        subject.app_id().as_str(),
                        subject.instance_id().as_str(),
                        &[program],
                    )
                    .map_err(|error| process_runtime_error(error, "access issuance"))?;
                let _previous = state.issued.insert(key, access.clone());
                access
            }
        };
        let call_id = state.next_call.checked_add(1).ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::ProcessUnavailable,
                "[PROCESS_UNAVAILABLE] the process call identity space is exhausted",
            )
        })?;
        state.next_call = call_id;
        let cancellation = Cancellation::new();
        let _previous = state.active.insert(
            call_id,
            ActiveProcessCall {
                subject: subject.clone(),
                cancellation: cancellation.clone(),
            },
        );
        Ok((
            access,
            ProcessActiveCall {
                state: Arc::clone(&self.state),
                id: call_id,
                cancellation,
            },
        ))
    }

    /// Returns whether `access` is still the live issued access for the exact
    /// subject and program key.
    pub(crate) fn holds(
        &self,
        subject: &CapabilitySubject,
        program: &str,
        access: &ProcessAccess,
    ) -> bool {
        lock(&self.state)
            .issued
            .get(&(subject.clone(), program.to_owned()))
            .is_some_and(|current| current == access)
    }

    /// Revokes one exact activation subject's issued accesses and cancels its
    /// active calls.
    pub(crate) fn revoke_subject(&self, subject: &CapabilitySubject) {
        self.revoke_matching(
            |issued_subject, _program| issued_subject == subject,
            |active_subject| active_subject == subject,
        );
    }

    /// Revokes every issued access and active call of one plugin in one app
    /// instance.
    pub(crate) fn revoke_plugin(&self, instance_id: &AppInstanceId, plugin_id: &PluginId) {
        self.revoke_matching(
            |subject, _program| {
                subject.instance_id() == instance_id && subject.plugin_id() == plugin_id
            },
            |subject| subject.instance_id() == instance_id && subject.plugin_id() == plugin_id,
        );
    }

    /// Revokes every issued access and active call in one app instance.
    pub(crate) fn revoke_instance(&self, instance_id: &AppInstanceId) {
        self.revoke_matching(
            |subject, _program| subject.instance_id() == instance_id,
            |subject| subject.instance_id() == instance_id,
        );
    }

    /// Revokes every issued access and active call bound to one kernel scope.
    pub(crate) fn revoke_scope(&self, scope_id: ScopeId) {
        self.revoke_matching(
            |subject, _program| subject.scope_id() == scope_id,
            |subject| subject.scope_id() == scope_id,
        );
    }

    /// Revokes every issued access and cancels every active call, used when
    /// the runtime is dropped.
    pub(crate) fn revoke_all(&self) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let mut state = lock(&self.state);
        let issued = std::mem::take(&mut state.issued);
        let active = std::mem::take(&mut state.active);
        drop(state);
        for access in issued.values() {
            let _revoked = backend.revoke_access(access);
        }
        for call in active.values() {
            call.cancellation.cancel();
        }
    }

    /// Stops one app instance: cancels active runs, revokes its issued
    /// accesses, permanently marks its identity stopped in this authority,
    /// revokes any backend tokens and asks the backend to stop the instance.
    ///
    /// A runtime without a process backend treats the stop as a no-op.
    /// Repeated stops are idempotent; cleanup failure after revocation is
    /// returned as a structured runtime error while the instance identity
    /// stays stopped.
    pub(crate) fn stop_instance(
        &self,
        app_id: &str,
        instance_id: &AppInstanceId,
    ) -> Result<(), RuntimeError> {
        let Some(backend) = self.backend.clone() else {
            return Ok(());
        };
        let mut state = lock(&self.state);
        let _inserted = state
            .stopped_instances
            .insert((app_id.to_owned(), instance_id.as_str().to_owned()));
        let mut revoked = Vec::new();
        let keys: Vec<(CapabilitySubject, String)> = state
            .issued
            .keys()
            .filter(|(subject, _program)| {
                subject.app_id().as_str() == app_id && subject.instance_id() == instance_id
            })
            .cloned()
            .collect();
        for key in keys {
            if let Some(access) = state.issued.remove(&key) {
                revoked.push(access);
            }
        }
        let active_ids: Vec<u64> = state
            .active
            .iter()
            .filter(|(_id, call)| {
                call.subject.app_id().as_str() == app_id
                    && call.subject.instance_id() == instance_id
            })
            .map(|(id, _call)| *id)
            .collect();
        let mut active = Vec::new();
        for id in active_ids {
            if let Some(call) = state.active.remove(&id) {
                active.push(call.cancellation);
            }
        }
        drop(state);
        for access in &revoked {
            let _revoked = backend.revoke_access(access);
        }
        for cancellation in active {
            cancellation.cancel();
        }
        backend
            .stop_instance(app_id, instance_id.as_str())
            .map(|_revoked| ())
            .map_err(|error| process_runtime_error(error, "instance stop"))
    }

    fn revoke_matching(
        &self,
        mut issued_predicate: impl FnMut(&CapabilitySubject, &str) -> bool,
        mut active_predicate: impl FnMut(&CapabilitySubject) -> bool,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let mut state = lock(&self.state);
        let keys: Vec<(CapabilitySubject, String)> = state
            .issued
            .keys()
            .filter(|(subject, program)| issued_predicate(subject, program))
            .cloned()
            .collect();
        let mut revoked = Vec::new();
        for key in keys {
            if let Some(access) = state.issued.remove(&key) {
                revoked.push(access);
            }
        }
        let active_ids: Vec<u64> = state
            .active
            .iter()
            .filter(|(_id, call)| active_predicate(&call.subject))
            .map(|(id, _call)| *id)
            .collect();
        let mut active = Vec::new();
        for id in active_ids {
            if let Some(call) = state.active.remove(&id) {
                active.push(call.cancellation);
            }
        }
        drop(state);
        for access in &revoked {
            let _revoked = backend.revoke_access(access);
        }
        for cancellation in active {
            cancellation.cancel();
        }
    }
}

/// Maps one structured process adapter failure to a runtime error without
/// forwarding executable paths, working directories, environment values,
/// stdout/stderr bytes or runner diagnostics.
pub(crate) fn process_runtime_error(error: ProcessError, operation: &str) -> RuntimeError {
    let code = match error.code() {
        ProcessErrorCode::InvalidConfig
        | ProcessErrorCode::Unavailable
        | ProcessErrorCode::SandboxUnavailable => RuntimeErrorCode::ProcessUnavailable,
        ProcessErrorCode::InvalidIdentity
        | ProcessErrorCode::InvalidRequest
        | ProcessErrorCode::ArgumentDenied
        | ProcessErrorCode::AccessDenied
        | ProcessErrorCode::Revoked
        | ProcessErrorCode::ExecutableDenied
        | ProcessErrorCode::OutputLimitExceeded => RuntimeErrorCode::ProcessRejected,
        ProcessErrorCode::Cancelled => RuntimeErrorCode::Cancelled,
        ProcessErrorCode::Timeout | ProcessErrorCode::SpawnFailed | ProcessErrorCode::IoFailed => {
            RuntimeErrorCode::ProcessFailed
        }
    };
    RuntimeError::new(
        code,
        format!(
            "[{}] {} during process {operation}",
            error.code(),
            process_error_detail(error.code())
        ),
    )
}

/// Returns a path-, environment- and output-free diagnostic for one process
/// adapter failure code.
pub(crate) const fn process_error_detail(code: ProcessErrorCode) -> &'static str {
    match code {
        ProcessErrorCode::InvalidConfig => "the process backend configuration is unusable",
        ProcessErrorCode::InvalidIdentity => "the process caller identity is invalid",
        ProcessErrorCode::InvalidRequest => {
            "a process request program, timeout or argument is malformed or out of bounds"
        }
        ProcessErrorCode::ArgumentDenied => {
            "a process argument is empty, contains control bytes, contains a parent traversal segment or exceeds the configured limits"
        }
        ProcessErrorCode::AccessDenied => "the process access was rejected by the backend",
        ProcessErrorCode::Revoked => {
            "the process access was revoked or its app instance stopped"
        }
        ProcessErrorCode::ExecutableDenied => {
            "the requested program is not in the host executable allowlist or approved for this access"
        }
        ProcessErrorCode::SandboxUnavailable => {
            "the process backend cannot enforce the requested OS sandbox boundary"
        }
        ProcessErrorCode::OutputLimitExceeded => {
            "the process output exceeded a configured stdout or stderr quota"
        }
        ProcessErrorCode::Timeout => "the process exceeded its deadline",
        ProcessErrorCode::Cancelled => "the process operation was cancelled",
        ProcessErrorCode::SpawnFailed => "the allowlisted executable could not be spawned",
        ProcessErrorCode::IoFailed => "capturing or waiting for the process failed",
        ProcessErrorCode::Unavailable => "the process backend is unavailable",
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_failures_map_to_stable_codes_without_leaking_paths_or_output() {
        let unavailable = process_runtime_error(
            ProcessError::new(
                ProcessErrorCode::SandboxUnavailable,
                "OS sandbox unavailable for /secret/bin/tool with env SECRET=abc",
            ),
            "run",
        );
        assert_eq!(unavailable.code(), RuntimeErrorCode::ProcessUnavailable);
        assert!(unavailable
            .message()
            .contains("PROCESS_SANDBOX_UNAVAILABLE"));
        assert!(!unavailable.message().contains("/secret/bin/tool"));
        assert!(!unavailable.message().contains("SECRET"));

        let rejected = process_runtime_error(
            ProcessError::new(
                ProcessErrorCode::ExecutableDenied,
                "program `secret-tool` is not allowlisted at /secret/path",
            ),
            "access issuance",
        );
        assert_eq!(rejected.code(), RuntimeErrorCode::ProcessRejected);
        assert!(rejected.message().contains("PROCESS_EXECUTABLE_DENIED"));
        assert!(!rejected.message().contains("/secret/path"));

        let failed = process_runtime_error(
            ProcessError::new(
                ProcessErrorCode::SpawnFailed,
                "cannot spawn allowlisted executable `/secret/bin/tool`: denied",
            ),
            "run",
        );
        assert_eq!(failed.code(), RuntimeErrorCode::ProcessFailed);
        assert!(failed.message().contains("PROCESS_SPAWN_FAILED"));
        assert!(!failed.message().contains("/secret/bin/tool"));
    }
}
