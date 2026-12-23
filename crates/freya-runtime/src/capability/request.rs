//! Versioned capability requests and declarations (`capability/v1`).
//!
//! A [`CapabilityRequest`] is one entry in the closed capability vocabulary
//! sufficient for the documented package manifest examples and the tool and
//! model method boundaries. A [`CapabilityDeclaration`] is the versioned set a
//! package manifest or configuration declares. Declarations are requests only:
//! they never grant authority, and only a host approval through the
//! [`HostCapabilityBroker`](crate::HostCapabilityBroker) can produce an
//! effective [`CapabilityGrant`](crate::CapabilityGrant).
//!
//! The vocabulary is plain owned data with no OS, Lua or presentation type.
//! Every request family has a stable lowercase spelling and every parameter
//! has a closed validation rule, so an unknown capability cannot be
//! represented and a request can never widen into a different family.

use std::collections::BTreeSet;
use std::fmt;

use crate::error::{RuntimeError, RuntimeErrorCode};

/// Version of the capability request and grant vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapabilityVersion {
    /// Version 1, spelled `capability/v1` in manifests and diagnostics.
    V1,
}

impl CapabilityVersion {
    /// The capability vocabulary version the runtime currently implements.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable version spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "capability/v1",
        }
    }
}

impl fmt::Display for CapabilityVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The namespace scope of an app-private storage capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StorageScope {
    /// App-private storage shared by the app's instances.
    App,
    /// Storage isolated to one app instance.
    Instance,
}

impl StorageScope {
    /// Returns the stable lowercase scope spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Instance => "instance",
        }
    }
}

impl fmt::Display for StorageScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One exact network host admitted by a network capability.
///
/// The value is a lowercase ASCII hostname without a scheme, port, path or
/// wildcard. The allowlist entry is closed and exact: a grant for one host
/// never admits another host, and no broadened pattern can be represented.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NetworkHost(String);

impl NetworkHost {
    /// Maximum UTF-8 byte length of a network host.
    pub const MAX_HOST_BYTES: usize = 253;

    /// Maximum UTF-8 byte length of one DNS label.
    const MAX_LABEL_BYTES: usize = 63;

    /// Creates a validated exact host allowlist entry.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `host` is empty,
    /// longer than [`NetworkHost::MAX_HOST_BYTES`] bytes, uppercase, contains
    /// a scheme, port, path, wildcard or other unsupported character, or has
    /// an empty, overlong or hyphen-edged label.
    pub fn new(host: impl Into<String>) -> Result<Self, RuntimeError> {
        let host = host.into();
        if !valid_host(&host) {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                format!("`{host}` is not a valid lowercase exact network host"),
            ));
        }
        Ok(Self(host))
    }

    /// Returns the exact lowercase host.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NetworkHost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > NetworkHost::MAX_HOST_BYTES {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= NetworkHost::MAX_LABEL_BYTES
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    })
}

/// One capability a package manifest or configuration declares.
///
/// A request is a declaration, never authority. The broker records it with
/// [`HostCapabilityBroker::declare`](crate::HostCapabilityBroker::declare) and
/// refuses any check for it until the host approves a matching
/// [`CapabilityGrant`](crate::CapabilityGrant) for the same subject.
///
/// Variants form a closed vocabulary: app-private storage at an explicit
/// scope, exact network hosts, host-approved child process execution,
/// host-resolved local asset access (never arbitrary filesystem paths), model
/// provider calls and tool calls through the guarded dispatcher. No other
/// capability can be spelled, and a grant for one variant never satisfies
/// another.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapabilityRequest {
    /// App-private storage at the declared namespace scope.
    Storage(StorageScope),
    /// Network access to one exact host.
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

impl CapabilityRequest {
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
}

impl fmt::Display for CapabilityRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A versioned set of capability requests declared by a package manifest or
/// configuration.
///
/// Duplicate requests collapse into one and the set keeps a stable order.
/// Recording a declaration never grants authority: the declared requests can
/// only be satisfied when the host approves matching
/// [`CapabilityGrant`](crate::CapabilityGrant) values for the same
/// [`CapabilitySubject`](crate::CapabilitySubject).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityDeclaration {
    version: CapabilityVersion,
    requests: Vec<CapabilityRequest>,
}

impl CapabilityDeclaration {
    /// Creates a version 1 declaration from requested capabilities.
    pub fn new(requests: impl IntoIterator<Item = CapabilityRequest>) -> Self {
        let requests: BTreeSet<CapabilityRequest> = requests.into_iter().collect();
        Self {
            version: CapabilityVersion::CURRENT,
            requests: requests.into_iter().collect(),
        }
    }

    /// Creates an empty declaration that requests nothing.
    pub fn empty() -> Self {
        Self::new(std::iter::empty())
    }

    /// Returns the capability vocabulary version carried by the declaration.
    pub const fn version(&self) -> CapabilityVersion {
        self.version
    }

    /// Returns the declared requests in stable order.
    pub fn requests(&self) -> &[CapabilityRequest] {
        &self.requests
    }

    /// Returns whether `request` is one of the declared requests.
    pub fn contains(&self, request: &CapabilityRequest) -> bool {
        self.requests.binary_search(request).is_ok()
    }

    /// Returns whether the declaration requests nothing.
    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }
}

impl Default for CapabilityDeclaration {
    fn default() -> Self {
        Self::empty()
    }
}
