//! Runtime-owned storage authority over the replaceable storage adapter.
//!
//! [`StorageAuthority`] holds the host-configured [`StorageBackend`] and a
//! short-lived synchronous issuance cache keyed by the exact live capability
//! subject and storage scope. The cache never grants authority: the runtime
//! resolves the live caller subject and checks the Host Capability Broker for
//! `CapabilityRequest::Storage(scope)` before every storage operation, and the
//! callback passed to [`StorageAuthority::access_for`] rechecks that decision
//! while the issuance lock is held so a concurrent revocation cannot leave a
//! stale access behind. Issued [`StorageAccess`] tokens stay in Rust; Lua
//! never sees a token, namespace identity, root or filesystem path.
//!
//! Every revocation helper removes matching cached accesses under the same
//! synchronous lock and revokes each removed token with
//! [`StorageBackend::revoke_access`] before releasing authority. An instance
//! stop additionally calls [`StorageBackend::stop_instance`] with the
//! runtime-resolved app package and instance identities, clearing ephemeral
//! storage while preserving app-persistent storage. No asynchronous work or
//! Lua callback runs while the lock is held.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_capabilities::storage::{StorageAccess, StorageBackend, StorageError, StorageErrorCode};
use freya_capabilities::StorageScope as BackendStorageScope;
use freya_kernel::{PluginId, ScopeId};

use crate::capability::{CapabilitySubject, StorageScope};
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;

pub(crate) struct StorageAuthority {
    backend: Option<Arc<dyn StorageBackend>>,
    state: Mutex<StorageAuthorityState>,
}

#[derive(Default)]
struct StorageAuthorityState {
    issued: BTreeMap<(CapabilitySubject, StorageScope), StorageAccess>,
    stopped_instances: BTreeSet<(String, String)>,
}

impl StorageAuthority {
    /// Creates an authority over an optional host-configured storage backend.
    pub(crate) fn new(backend: Option<Arc<dyn StorageBackend>>) -> Self {
        Self {
            backend,
            state: Mutex::new(StorageAuthorityState::default()),
        }
    }

    /// Returns the configured storage backend or a fail-closed unavailable
    /// error.
    pub(crate) fn backend(&self) -> Result<Arc<dyn StorageBackend>, RuntimeError> {
        self.backend.clone().ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::StorageUnavailable,
                "the runtime has no configured storage backend",
            )
        })
    }

    /// Returns the issued access for one exact subject and scope, authorizing
    /// and issuing through the host backend on first use.
    ///
    /// `authorize` runs while the issuance lock is held and rechecks the Host
    /// Capability Broker decision for this exact call, so a revocation that
    /// completed before the lock was acquired rejects before any backend
    /// issuance. A revocation that needs to run while issuance holds the lock
    /// waits, observes the inserted token and revokes it. Issuance calls the
    /// synchronous backend without any await while holding the lock.
    pub(crate) fn access_for(
        &self,
        subject: &CapabilitySubject,
        scope: StorageScope,
        authorize: impl FnOnce() -> Result<(), RuntimeError>,
    ) -> Result<StorageAccess, RuntimeError> {
        let backend = self.backend()?;
        let mut state = lock(&self.state);
        let instance_key = (
            subject.app_id().as_str().to_owned(),
            subject.instance_id().as_str().to_owned(),
        );
        if state.stopped_instances.contains(&instance_key) {
            return Err(RuntimeError::new(
                RuntimeErrorCode::StorageRejected,
                "[STORAGE_REVOKED] the app instance has stopped and cannot receive storage access",
            ));
        }
        authorize()?;
        let key = (subject.clone(), scope);
        if let Some(access) = state.issued.get(&key) {
            return Ok(access.clone());
        }
        let access = backend
            .issue_access(
                subject.app_id().as_str(),
                subject.instance_id().as_str(),
                backend_scope(scope),
            )
            .map_err(|error| storage_runtime_error(error, "access issuance"))?;
        let _previous = state.issued.insert(key, access.clone());
        Ok(access)
    }

    /// Returns whether `access` is still the live issued access for the exact
    /// subject and scope.
    pub(crate) fn holds(
        &self,
        subject: &CapabilitySubject,
        scope: StorageScope,
        access: &StorageAccess,
    ) -> bool {
        lock(&self.state)
            .issued
            .get(&(subject.clone(), scope))
            .is_some_and(|current| current == access)
    }

    /// Revokes one exact activation subject's issued accesses.
    pub(crate) fn revoke_subject(&self, subject: &CapabilitySubject) {
        self.revoke_matching(|(issued_subject, _scope)| issued_subject == subject);
    }

    /// Revokes every issued access of one plugin in one app instance.
    pub(crate) fn revoke_plugin(&self, instance_id: &AppInstanceId, plugin_id: &PluginId) {
        self.revoke_matching(|(subject, _scope)| {
            subject.instance_id() == instance_id && subject.plugin_id() == plugin_id
        });
    }

    /// Revokes every issued access in one app instance.
    pub(crate) fn revoke_instance(&self, instance_id: &AppInstanceId) {
        self.revoke_matching(|(subject, _scope)| subject.instance_id() == instance_id);
    }

    /// Revokes every issued access bound to one kernel scope.
    pub(crate) fn revoke_scope(&self, scope_id: ScopeId) {
        self.revoke_matching(|(subject, _scope)| subject.scope_id() == scope_id);
    }

    /// Revokes every issued access, used when the runtime is dropped.
    pub(crate) fn revoke_all(&self) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let mut state = lock(&self.state);
        let issued = std::mem::take(&mut state.issued);
        drop(state);
        for access in issued.values() {
            let _revoked = backend.revoke_access(access);
        }
    }

    /// Stops one app instance: revokes its issued accesses, permanently marks
    /// its identity stopped in this authority, revokes any backend tokens and
    /// asks the backend to clear its ephemeral namespace while preserving
    /// app-persistent storage.
    ///
    /// A runtime without a storage backend treats the stop as a no-op. Repeated
    /// stops are idempotent; cleanup failure after revocation is returned as a
    /// structured runtime error while the instance identity stays stopped.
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
        let keys: Vec<(CapabilitySubject, StorageScope)> = state
            .issued
            .keys()
            .filter(|(subject, _scope)| {
                subject.app_id().as_str() == app_id && subject.instance_id() == instance_id
            })
            .cloned()
            .collect();
        for key in keys {
            if let Some(access) = state.issued.remove(&key) {
                revoked.push(access);
            }
        }
        drop(state);
        for access in &revoked {
            let _revoked = backend.revoke_access(access);
        }
        backend
            .stop_instance(app_id, instance_id.as_str())
            .map(|_revoked| ())
            .map_err(|error| storage_runtime_error(error, "instance stop"))
    }

    fn revoke_matching(
        &self,
        mut predicate: impl FnMut(&(CapabilitySubject, StorageScope)) -> bool,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let mut state = lock(&self.state);
        let keys: Vec<(CapabilitySubject, StorageScope)> = state
            .issued
            .keys()
            .filter(|key| predicate(key))
            .cloned()
            .collect();
        let mut revoked = Vec::new();
        for key in keys {
            if let Some(access) = state.issued.remove(&key) {
                revoked.push(access);
            }
        }
        drop(state);
        for access in &revoked {
            let _revoked = backend.revoke_access(access);
        }
    }
}

/// Maps a runtime storage scope onto the storage adapter scope at the seam.
pub(crate) const fn backend_scope(scope: StorageScope) -> BackendStorageScope {
    match scope {
        StorageScope::App => BackendStorageScope::App,
        StorageScope::Instance => BackendStorageScope::Instance,
    }
}

/// Maps one structured storage adapter failure to a runtime error without
/// leaking storage paths, roots, namespace identities or value bytes.
pub(crate) fn storage_runtime_error(error: StorageError, operation: &str) -> RuntimeError {
    let code = match error.code() {
        StorageErrorCode::Unavailable | StorageErrorCode::InvalidConfig => {
            RuntimeErrorCode::StorageUnavailable
        }
        StorageErrorCode::InvalidData => RuntimeErrorCode::StorageFailed,
        StorageErrorCode::InvalidNamespace
        | StorageErrorCode::InvalidKey
        | StorageErrorCode::InvalidArgument
        | StorageErrorCode::PathEscape
        | StorageErrorCode::AccessDenied
        | StorageErrorCode::Revoked
        | StorageErrorCode::KeyConflict
        | StorageErrorCode::QuotaExceeded => RuntimeErrorCode::StorageRejected,
    };
    RuntimeError::new(
        code,
        format!(
            "[{}] {} during storage {operation}",
            error.code(),
            storage_error_detail(error.code())
        ),
    )
}

/// Returns a path-free diagnostic for one storage adapter failure code.
pub(crate) const fn storage_error_detail(code: StorageErrorCode) -> &'static str {
    match code {
        StorageErrorCode::InvalidConfig => "the storage backend configuration is unusable",
        StorageErrorCode::InvalidNamespace => "the storage namespace identity is invalid",
        StorageErrorCode::InvalidKey => "the storage key or prefix is invalid",
        StorageErrorCode::InvalidArgument => "a storage argument is out of bounds",
        StorageErrorCode::PathEscape => "the storage key or namespace path is not confined",
        StorageErrorCode::AccessDenied => "the storage access was rejected by the backend",
        StorageErrorCode::Revoked => "the storage access was revoked or its app instance stopped",
        StorageErrorCode::KeyConflict => {
            "the storage key conflicts with an existing key or directory"
        }
        StorageErrorCode::QuotaExceeded => "a configured storage quota or value limit was exceeded",
        StorageErrorCode::InvalidData => "persisted storage data is invalid",
        StorageErrorCode::Unavailable => "the storage backend is unavailable",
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
    fn adapter_failures_map_to_stable_codes_without_leaking_paths() {
        let unavailable = storage_runtime_error(
            StorageError::new(
                StorageErrorCode::Unavailable,
                "cannot clear ephemeral storage at /secret/root/path",
            ),
            "write",
        );
        assert_eq!(unavailable.code(), RuntimeErrorCode::StorageUnavailable);
        assert!(unavailable.message().contains("STORAGE_UNAVAILABLE"));
        assert!(!unavailable.message().contains("/secret/root/path"));

        let rejected = storage_runtime_error(
            StorageError::new(
                StorageErrorCode::PathEscape,
                "storage namespace `/secret/root` resolves outside root",
            ),
            "read",
        );
        assert_eq!(rejected.code(), RuntimeErrorCode::StorageRejected);
        assert!(rejected.message().contains("STORAGE_PATH_ESCAPE"));
        assert!(!rejected.message().contains("/secret/root"));

        let failed = storage_runtime_error(
            StorageError::new(StorageErrorCode::InvalidData, "corrupt record at /secret"),
            "list",
        );
        assert_eq!(failed.code(), RuntimeErrorCode::StorageFailed);
        assert!(failed.message().contains("STORAGE_INVALID_DATA"));
        assert!(!failed.message().contains("/secret"));
    }

    #[test]
    fn storage_scopes_map_exactly_to_the_adapter_scope() {
        assert_eq!(backend_scope(StorageScope::App), BackendStorageScope::App);
        assert_eq!(
            backend_scope(StorageScope::Instance),
            BackendStorageScope::Instance
        );
    }
}
