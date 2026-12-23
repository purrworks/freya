//! Runtime-owned network authority over the replaceable network adapter.
//!
//! [`NetworkAuthority`] holds the host-configured [`NetworkBackend`] and a
//! short-lived synchronous issuance cache keyed by the exact live capability
//! subject and exact backend [`BackendNetworkHost`]. The cache never grants
//! authority: the runtime resolves the live caller subject, validates the
//! exact host and checks the Host Capability Broker for
//! `CapabilityRequest::Network(host)` before every network operation, and the
//! callback passed to [`NetworkAuthority::begin_call`] rechecks that decision
//! while the issuance lock is held so a concurrent revocation cannot leave a
//! stale access behind. Each issued [`NetworkAccess`] is scoped to exactly the
//! one requested host, so a grant for one host can never widen to another
//! host, subdomain or subject. Issued access tokens stay in Rust; Lua never
//! sees a token, host allowlist, transport setting or payload byte in an
//! error.
//!
//! Every revocation helper removes matching cached accesses and matching active
//! call cancellation tokens under the same synchronous lock, revokes each
//! removed token with [`NetworkBackend::revoke_access`] and cancels each active
//! call token before releasing authority. An instance stop additionally calls
//! [`NetworkBackend::stop_instance`] with the runtime-resolved app package and
//! instance identities, permanently tombstoning that instance in this
//! authority. No asynchronous work, backend await or Lua callback runs while
//! the lock is held; the backend `send` future is driven on the runtime Tokio
//! host executor after issuance returns.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_capabilities::{
    NetworkAccess, NetworkBackend, NetworkError, NetworkErrorCode,
    NetworkHost as BackendNetworkHost,
};
use freya_kernel::{Cancellation, PluginId, ScopeId};

use crate::capability::CapabilitySubject;
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;

pub(crate) struct NetworkAuthority {
    backend: Option<Arc<dyn NetworkBackend>>,
    state: Arc<Mutex<NetworkAuthorityState>>,
}

struct NetworkAuthorityState {
    issued: BTreeMap<(CapabilitySubject, BackendNetworkHost), NetworkAccess>,
    active: BTreeMap<u64, ActiveNetworkCall>,
    next_call: u64,
    stopped_instances: BTreeSet<(String, String)>,
}

struct ActiveNetworkCall {
    subject: CapabilitySubject,
    cancellation: Cancellation,
}

/// One in-flight network call registered with the authority.
///
/// Dropping the call guard removes its active-call registration. While it is
/// alive, revocation and instance stop cancel its kernel cancellation token so
/// the backend stops promptly instead of running to completion after its
/// authority was removed.
pub(crate) struct NetworkActiveCall {
    state: Arc<Mutex<NetworkAuthorityState>>,
    id: u64,
    cancellation: Cancellation,
}

impl NetworkActiveCall {
    /// Returns the kernel cancellation token passed to the network backend.
    pub(crate) fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }
}

impl Drop for NetworkActiveCall {
    fn drop(&mut self) {
        let _removed = lock(&self.state).active.remove(&self.id);
    }
}

impl NetworkAuthority {
    /// Creates an authority over an optional host-configured network backend.
    pub(crate) fn new(backend: Option<Arc<dyn NetworkBackend>>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(NetworkAuthorityState {
                issued: BTreeMap::new(),
                active: BTreeMap::new(),
                next_call: 0,
                stopped_instances: BTreeSet::new(),
            })),
        }
    }

    /// Returns the configured network backend or a fail-closed unavailable
    /// error.
    pub(crate) fn backend(&self) -> Result<Arc<dyn NetworkBackend>, RuntimeError> {
        self.backend.clone().ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::NetworkUnavailable,
                "[NETWORK_UNAVAILABLE] the runtime has no configured network backend",
            )
        })
    }

    /// Issues or reuses the host-scoped access for one exact subject and exact
    /// host, and registers one active call cancellation token.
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
        host: &BackendNetworkHost,
        authorize: impl FnOnce() -> Result<(), RuntimeError>,
    ) -> Result<(NetworkAccess, NetworkActiveCall), RuntimeError> {
        let backend = self.backend()?;
        let mut state = lock(&self.state);
        let instance_key = (
            subject.app_id().as_str().to_owned(),
            subject.instance_id().as_str().to_owned(),
        );
        if state.stopped_instances.contains(&instance_key) {
            return Err(RuntimeError::new(
                RuntimeErrorCode::NetworkRejected,
                "[NETWORK_REVOKED] the app instance has stopped and cannot receive network access",
            ));
        }
        authorize()?;
        let key = (subject.clone(), host.clone());
        let access = match state.issued.get(&key) {
            Some(access) => access.clone(),
            None => {
                let access = backend
                    .issue_access(
                        subject.app_id().as_str(),
                        subject.instance_id().as_str(),
                        std::slice::from_ref(host),
                    )
                    .map_err(|error| network_runtime_error(error, "access issuance"))?;
                let _previous = state.issued.insert(key, access.clone());
                access
            }
        };
        let call_id = state.next_call.checked_add(1).ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::NetworkUnavailable,
                "[NETWORK_UNAVAILABLE] the network call identity space is exhausted",
            )
        })?;
        state.next_call = call_id;
        let cancellation = Cancellation::new();
        let _previous = state.active.insert(
            call_id,
            ActiveNetworkCall {
                subject: subject.clone(),
                cancellation: cancellation.clone(),
            },
        );
        Ok((
            access,
            NetworkActiveCall {
                state: Arc::clone(&self.state),
                id: call_id,
                cancellation,
            },
        ))
    }

    /// Returns whether `access` is still the live issued access for the exact
    /// subject and host.
    pub(crate) fn holds(
        &self,
        subject: &CapabilitySubject,
        host: &BackendNetworkHost,
        access: &NetworkAccess,
    ) -> bool {
        lock(&self.state)
            .issued
            .get(&(subject.clone(), host.clone()))
            .is_some_and(|current| current == access)
    }

    /// Revokes one exact activation subject's issued accesses and cancels its
    /// active calls.
    pub(crate) fn revoke_subject(&self, subject: &CapabilitySubject) {
        self.revoke_matching(
            |issued_subject, _host| issued_subject == subject,
            |active_subject| active_subject == subject,
        );
    }

    /// Revokes every issued access and active call of one plugin in one app
    /// instance.
    pub(crate) fn revoke_plugin(&self, instance_id: &AppInstanceId, plugin_id: &PluginId) {
        self.revoke_matching(
            |subject, _host| {
                subject.instance_id() == instance_id && subject.plugin_id() == plugin_id
            },
            |subject| subject.instance_id() == instance_id && subject.plugin_id() == plugin_id,
        );
    }

    /// Revokes every issued access and active call in one app instance.
    pub(crate) fn revoke_instance(&self, instance_id: &AppInstanceId) {
        self.revoke_matching(
            |subject, _host| subject.instance_id() == instance_id,
            |subject| subject.instance_id() == instance_id,
        );
    }

    /// Revokes every issued access and active call bound to one kernel scope.
    pub(crate) fn revoke_scope(&self, scope_id: ScopeId) {
        self.revoke_matching(
            |subject, _host| subject.scope_id() == scope_id,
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

    /// Stops one app instance: cancels active calls, revokes its issued
    /// accesses, permanently marks its identity stopped in this authority,
    /// revokes any backend tokens and asks the backend to stop the instance.
    ///
    /// A runtime without a network backend treats the stop as a no-op.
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
        let keys: Vec<(CapabilitySubject, BackendNetworkHost)> = state
            .issued
            .keys()
            .filter(|(subject, _host)| {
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
            .map_err(|error| network_runtime_error(error, "instance stop"))
    }

    fn revoke_matching(
        &self,
        mut issued_predicate: impl FnMut(&CapabilitySubject, &BackendNetworkHost) -> bool,
        mut active_predicate: impl FnMut(&CapabilitySubject) -> bool,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let mut state = lock(&self.state);
        let keys: Vec<(CapabilitySubject, BackendNetworkHost)> = state
            .issued
            .keys()
            .filter(|(subject, host)| issued_predicate(subject, host))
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

/// Maps one structured network adapter failure to a runtime error without
/// forwarding host paths, transport settings or payload bytes.
pub(crate) fn network_runtime_error(error: NetworkError, operation: &str) -> RuntimeError {
    let code = match error.code() {
        NetworkErrorCode::InvalidConfig
        | NetworkErrorCode::Unavailable
        | NetworkErrorCode::TransportUnavailable
        | NetworkErrorCode::TimeoutUnenforced => RuntimeErrorCode::NetworkUnavailable,
        NetworkErrorCode::TransportFailed | NetworkErrorCode::Timeout => {
            RuntimeErrorCode::NetworkFailed
        }
        NetworkErrorCode::Cancelled => RuntimeErrorCode::Cancelled,
        NetworkErrorCode::InvalidIdentity
        | NetworkErrorCode::InvalidHost
        | NetworkErrorCode::InvalidRequest
        | NetworkErrorCode::AccessDenied
        | NetworkErrorCode::Revoked
        | NetworkErrorCode::HostDenied
        | NetworkErrorCode::RequestTooLarge
        | NetworkErrorCode::ResponseTooLarge => RuntimeErrorCode::NetworkRejected,
    };
    RuntimeError::new(
        code,
        format!(
            "[{}] {} during network {operation}",
            error.code(),
            network_error_detail(error.code())
        ),
    )
}

/// Returns a payload- and transport-free diagnostic for one network adapter
/// failure code.
pub(crate) const fn network_error_detail(code: NetworkErrorCode) -> &'static str {
    match code {
        NetworkErrorCode::InvalidConfig => "the network backend configuration is unusable",
        NetworkErrorCode::InvalidIdentity => "the network caller identity is invalid",
        NetworkErrorCode::InvalidHost => "the network host is not a valid lowercase exact host",
        NetworkErrorCode::InvalidRequest => {
            "a network request argument or timeout is malformed or out of bounds"
        }
        NetworkErrorCode::AccessDenied => "the network access was rejected by the backend",
        NetworkErrorCode::Revoked => "the network access was revoked or its app instance stopped",
        NetworkErrorCode::HostDenied => "the requested host is not approved by the network access",
        NetworkErrorCode::RequestTooLarge => {
            "the network request payload exceeds the configured limit"
        }
        NetworkErrorCode::ResponseTooLarge => {
            "the network response payload exceeds the configured limit"
        }
        NetworkErrorCode::Timeout => "the network request exceeded its deadline",
        NetworkErrorCode::Cancelled => "the network operation was cancelled",
        NetworkErrorCode::TimeoutUnenforced => {
            "the network deadline cannot be enforced by the configured backend"
        }
        NetworkErrorCode::TransportUnavailable => "no network transport backend is configured",
        NetworkErrorCode::TransportFailed => "the configured network transport failed",
        NetworkErrorCode::Unavailable => "the network backend is unavailable",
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
    fn adapter_failures_map_to_stable_codes_without_leaking_transport_details() {
        let unavailable = network_runtime_error(
            NetworkError::new(
                NetworkErrorCode::TransportUnavailable,
                "transport endpoint https://secret.internal/token=abc is missing",
            ),
            "request",
        );
        assert_eq!(unavailable.code(), RuntimeErrorCode::NetworkUnavailable);
        assert!(unavailable
            .message()
            .contains("NETWORK_TRANSPORT_UNAVAILABLE"));
        assert!(!unavailable.message().contains("secret.internal"));
        assert!(!unavailable.message().contains("token"));

        let rejected = network_runtime_error(
            NetworkError::new(
                NetworkErrorCode::HostDenied,
                "host `evil.example.com` rejected for payload secret-bytes",
            ),
            "request",
        );
        assert_eq!(rejected.code(), RuntimeErrorCode::NetworkRejected);
        assert!(rejected.message().contains("NETWORK_HOST_DENIED"));
        assert!(!rejected.message().contains("secret-bytes"));

        let failed = network_runtime_error(
            NetworkError::new(
                NetworkErrorCode::TransportFailed,
                "proxy at /secret/path failed",
            ),
            "request",
        );
        assert_eq!(failed.code(), RuntimeErrorCode::NetworkFailed);
        assert!(failed.message().contains("NETWORK_TRANSPORT_FAILED"));
        assert!(!failed.message().contains("/secret/path"));
    }
}
