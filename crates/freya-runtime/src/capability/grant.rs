//! Host-approved capability grants and effective grant sets.

use std::collections::BTreeSet;
use std::fmt;

use crate::capability::request::{CapabilityVersion, NetworkHost, StorageScope};
use crate::capability::CapabilityRequest;

/// One capability a host explicitly approved for a subject.
///
/// Constructing a grant value is plain data and registers no authority. Only
/// [`HostCapabilityBroker::approve`](crate::HostCapabilityBroker::approve)
/// records a grant as effective for one [`CapabilitySubject`](crate::CapabilitySubject)
/// after checking that it matches a request that subject declared.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapabilityGrant {
    /// App-private storage at the approved namespace scope.
    Storage(StorageScope),
    /// Network access to one approved exact host.
    Network(NetworkHost),
    /// Host-approved child process execution.
    Process,
    /// Access to host-resolved local asset handles; never raw filesystem paths.
    LocalAsset,
    /// Calls to the configured model provider.
    Model,
    /// Invocations through the runtime's guarded tool dispatcher.
    ToolCall,
}

impl CapabilityGrant {
    /// Returns the stable capability family spelling.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Storage(_) => "storage",
            Self::Network(_) => "network",
            Self::Process => "process",
            Self::LocalAsset => "local_asset",
            Self::Model => "model",
            Self::ToolCall => "tool_call",
        }
    }

    /// Returns whether this grant satisfies exactly `request`.
    ///
    /// Matching is exact and fail-closed: a grant never widens across
    /// capability families, scopes or network hosts. In particular a storage
    /// grant for [`StorageScope::App`] does not satisfy a request for
    /// [`StorageScope::Instance`], a `Model` grant does not imply `ToolCall`,
    /// and a network grant for one host does not admit another.
    pub fn allows(&self, request: &CapabilityRequest) -> bool {
        match (self, request) {
            (Self::Storage(granted), CapabilityRequest::Storage(requested)) => granted == requested,
            (Self::Network(granted), CapabilityRequest::Network(requested)) => granted == requested,
            (Self::Process, CapabilityRequest::Process) => true,
            (Self::LocalAsset, CapabilityRequest::LocalAsset) => true,
            (Self::Model, CapabilityRequest::Model) => true,
            (Self::ToolCall, CapabilityRequest::ToolCall) => true,
            _ => false,
        }
    }
}

impl fmt::Display for CapabilityGrant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The host-approved capability grants effective for one subject.
///
/// A set is plain owned data: only the `capability/v1` version and the
/// approved [`CapabilityGrant`] values. It never carries a Lua state, kernel
/// context, OS handle or other privileged capability object. The broker
/// computes the set from declared requests and host approvals; constructing
/// one directly records no authority anywhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveGrants {
    version: CapabilityVersion,
    grants: Vec<CapabilityGrant>,
}

impl EffectiveGrants {
    /// Creates a version 1 grant set from approved grants.
    ///
    /// Duplicate grants collapse and the set keeps a stable order.
    pub fn new(grants: impl IntoIterator<Item = CapabilityGrant>) -> Self {
        let grants: BTreeSet<CapabilityGrant> = grants.into_iter().collect();
        Self {
            version: CapabilityVersion::CURRENT,
            grants: grants.into_iter().collect(),
        }
    }

    /// Creates an empty grant set that authorizes nothing.
    pub fn empty() -> Self {
        Self::new(std::iter::empty())
    }

    /// Returns the capability vocabulary version carried by the set.
    pub const fn version(&self) -> CapabilityVersion {
        self.version
    }

    /// Returns the effective grants in stable order.
    pub fn grants(&self) -> &[CapabilityGrant] {
        &self.grants
    }

    /// Returns whether no grant is effective.
    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    /// Returns whether an effective grant satisfies `request`.
    pub fn allows(&self, request: &CapabilityRequest) -> bool {
        self.grants.iter().any(|grant| grant.allows(request))
    }

    /// Returns the first effective grant satisfying `request`, if any.
    pub fn matching(&self, request: &CapabilityRequest) -> Option<&CapabilityGrant> {
        self.grants.iter().find(|grant| grant.allows(request))
    }
}

impl Default for EffectiveGrants {
    fn default() -> Self {
        Self::empty()
    }
}
