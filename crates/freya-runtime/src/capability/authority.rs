//! The runtime-owned capability authority.
//!
//! [`CapabilityAuthority`] owns the single [`HostCapabilityBroker`] for one
//! runtime and serialises every declaration, approval, check and revocation
//! behind a short synchronous lock. Callers take the lock only for the broker
//! operation and release it before any future, realm command or callback runs,
//! so no asynchronous tool dispatch holds it across an await. Grants live here
//! and never in a `CallContext`, the Lua host or a Lua package.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::capability::{
    CapabilityDeclaration, CapabilityGrant, CapabilityRequest, CapabilitySubject, EffectiveGrants,
    HostCapabilityBroker,
};
use crate::error::RuntimeError;
use crate::identity::AppInstanceId;
use crate::network::NetworkAuthority;
use crate::process::ProcessAuthority;
use crate::storage::StorageAuthority;
use freya_kernel::{PluginId, ScopeId};

pub(crate) struct CapabilityAuthority {
    broker: Mutex<HostCapabilityBroker>,
    storage: Arc<StorageAuthority>,
    network: Arc<NetworkAuthority>,
    process: Arc<ProcessAuthority>,
}

impl CapabilityAuthority {
    /// Creates an empty authority without capability backends that grants
    /// nothing.
    pub(crate) fn new() -> Self {
        Self::with_authorities(
            Arc::new(StorageAuthority::new(None)),
            Arc::new(NetworkAuthority::new(None)),
            Arc::new(ProcessAuthority::new(None)),
        )
    }

    /// Creates an empty authority that owns the given storage, network and
    /// process authorities.
    pub(crate) fn with_authorities(
        storage: Arc<StorageAuthority>,
        network: Arc<NetworkAuthority>,
        process: Arc<ProcessAuthority>,
    ) -> Self {
        Self {
            broker: Mutex::new(HostCapabilityBroker::new()),
            storage,
            network,
            process,
        }
    }

    /// Records capability requests for `subject`; declarations never grant.
    pub(crate) fn declare(
        &self,
        subject: &CapabilitySubject,
        declaration: CapabilityDeclaration,
    ) -> Result<(), RuntimeError> {
        lock(&self.broker).declare(subject, declaration)
    }

    /// Records host approval of declared grants for `subject`.
    pub(crate) fn approve(
        &self,
        subject: &CapabilitySubject,
        grants: impl IntoIterator<Item = CapabilityGrant>,
    ) -> Result<EffectiveGrants, RuntimeError> {
        lock(&self.broker).approve(subject, grants)
    }

    /// Returns the approved effective grants for `subject`.
    pub(crate) fn effective_grants(&self, subject: &CapabilitySubject) -> EffectiveGrants {
        lock(&self.broker).effective_grants(subject)
    }

    /// Checks one capability request against `subject`'s effective grants.
    pub(crate) fn check(
        &self,
        subject: &CapabilitySubject,
        request: &CapabilityRequest,
    ) -> Result<CapabilityGrant, RuntimeError> {
        lock(&self.broker).check(subject, request)
    }

    /// Revokes one exact activation subject and its issued storage, network
    /// and process accesses and active calls.
    ///
    /// The broker lock is released before the capability authority locks are
    /// taken, so revocation never nests the locks and a capability call can
    /// re-check the broker while holding the issuance lock without deadlock.
    pub(crate) fn revoke_subject(&self, subject: &CapabilitySubject) -> bool {
        let revoked = lock(&self.broker).revoke_subject(subject);
        self.storage.revoke_subject(subject);
        self.network.revoke_subject(subject);
        self.process.revoke_subject(subject);
        revoked
    }

    /// Revokes every subject of one plugin in one app instance and its issued
    /// storage, network and process accesses and active calls.
    pub(crate) fn revoke_plugin(&self, instance_id: &AppInstanceId, plugin_id: &PluginId) -> usize {
        let revoked = lock(&self.broker).revoke_plugin(instance_id, plugin_id);
        self.storage.revoke_plugin(instance_id, plugin_id);
        self.network.revoke_plugin(instance_id, plugin_id);
        self.process.revoke_plugin(instance_id, plugin_id);
        revoked
    }

    /// Revokes every subject in one app instance and its issued storage,
    /// network and process accesses and active calls.
    pub(crate) fn revoke_instance(&self, instance_id: &AppInstanceId) -> usize {
        let revoked = lock(&self.broker).revoke_instance(instance_id);
        self.storage.revoke_instance(instance_id);
        self.network.revoke_instance(instance_id);
        self.process.revoke_instance(instance_id);
        revoked
    }

    /// Revokes every subject bound to one kernel scope and its issued storage,
    /// network and process accesses and active calls.
    pub(crate) fn revoke_scope(&self, scope_id: ScopeId) -> usize {
        let revoked = lock(&self.broker).revoke_scope(scope_id);
        self.storage.revoke_scope(scope_id);
        self.network.revoke_scope(scope_id);
        self.process.revoke_scope(scope_id);
        revoked
    }
}

impl Default for CapabilityAuthority {
    fn default() -> Self {
        Self::new()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
