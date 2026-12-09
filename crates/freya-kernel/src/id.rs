//! Kernel-owned identifiers used by services, scopes and generations.
//!
//! Most identifiers are opaque outside the kernel: callers receive them from
//! registration, activation and scope operations rather than constructing
//! them. [`OwnerId`] and [`Generation`] also expose explicit allocation so a
//! host can construct an [`EffectGroup`](crate::EffectGroup) without a running
//! kernel. Their [`Display`](std::fmt::Display) forms are stable, prefixed and
//! intended for diagnostics.
//!
//! Simpler than a new dependency, allocation uses a process-wide atomic
//! counter. Values therefore remain comparable and unique across every kernel
//! tree in the process, which keeps diagnostic output unambiguous when tests
//! or embedded hosts create more than one root scope.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_SCOPE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SERVICE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_OPERATION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_EVENT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SUBSCRIPTION_ID: AtomicU64 = AtomicU64::new(1);

/// The stable identity of one plugin in a kernel.
///
/// A plugin ID is a name chosen by the package that ships the plugin. It is
/// not allocated by the kernel and does not change across a reload, so it is
/// the key used for duplicate detection and for routing mount, unload and
/// reload requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginId(&'static str);

impl PluginId {
    /// Creates a plugin identity from its stable package name.
    ///
    /// Names should be unique within a kernel and stable across process
    /// restarts, for example `"freya.runtime.event_log"`.
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    /// Returns the stable plugin name.
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for PluginId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "plugin:{}", self.0)
    }
}

/// The identity of one plugin activation.
///
/// A fresh owner is allocated for every load, including a reload. It is
/// recorded on every registration the activation creates so that publication
/// and revocation can remove exactly the registrations owned by one
/// activation rather than matching registrations by name alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OwnerId(u64);

impl OwnerId {
    /// Allocates a fresh process-wide owner identity.
    ///
    /// The kernel allocates owners during activation. This constructor is
    /// public so hosts and tests can construct an [`EffectGroup`](crate::EffectGroup)
    /// without a running kernel; two calls never return the same owner.
    pub fn allocate() -> Self {
        Self(NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Returns the process-wide numeric form of this owner.
    pub const fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for OwnerId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "owner:{}", self.0)
    }
}

/// The identity of one scope in a scope tree.
///
/// A [`ScopeId`] is assigned when the scope is created and removed from its
/// tree index when the scope closes. It is distinct from the scope's position
/// in the tree: siblings have different IDs and isolation does not renumber
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopeId(u64);

impl ScopeId {
    pub(crate) fn allocate() -> Self {
        Self(NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed))
    }
}

impl fmt::Display for ScopeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "scope:{}", self.0)
    }
}

/// The identity of one service registration.
///
/// Replacing or unregistering a service discards its ID; resolving the
/// service again yields a handle with the new registration's ID. Already
/// issued handles keep the ID they were resolved with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServiceId(u64);

impl ServiceId {
    pub(crate) fn allocate() -> Self {
        Self(NEXT_SERVICE_ID.fetch_add(1, Ordering::Relaxed))
    }
}

impl fmt::Display for ServiceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "service:{}", self.0)
    }
}

/// The generation of one service registration.
///
/// Every registration and replacement receives a new generation. A
/// [`ServiceHandle`](crate::ServiceHandle) reports the generation whose value
/// it holds, so a caller can tell an old snapshot from a resolution that
/// happened after a replacement. Generations are process-wide monotonic;
/// equal generations always mean the same registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Generation(u64);

impl Generation {
    /// Allocates a fresh process-wide generation.
    ///
    /// The kernel allocates a generation for every mount and reload. Hosts and
    /// tests may allocate one when constructing an [`EffectGroup`](crate::EffectGroup)
    /// without a running kernel; equal generations always mean the same
    /// registration because the counter only moves forward.
    pub fn allocate() -> Self {
        Self(NEXT_GENERATION.fetch_add(1, Ordering::Relaxed))
    }
}

impl fmt::Display for Generation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "generation:{}", self.0)
    }
}

/// The identity of one mount, reload or restart operation.
///
/// A [`PluginId`] can have at most one operation in flight. Every mount,
/// reload and restart attempt allocates a fresh operation identity, and every
/// step that can publish, cancel or drain an activation checks it. The
/// identity is stable across the load retries of one operation, while the
/// [`Generation`] that the operation will publish moves forward, so a late
/// completion of an abandoned attempt is rejected twice over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OperationId(u64);

impl OperationId {
    pub(crate) fn allocate() -> Self {
        Self(NEXT_OPERATION_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Returns the process-wide numeric form of this operation.
    pub const fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "operation:{}", self.0)
    }
}

/// The identity of one dispatched event.
///
/// The identity is allocated by the kernel when an emitter starts a dispatch
/// and is preserved across the whole handler chain, including a payload
/// replacement by a transform handler. A child event emitted from a handler
/// gets its own identity and records this one as its parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId(u64);

impl EventId {
    pub(crate) fn allocate() -> Self {
        Self(NEXT_EVENT_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Returns the process-wide numeric form of this event identity.
    pub const fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "event:{}", self.0)
    }
}

/// The identity of one event subscription.
///
/// Subscriptions are ordered by identity within one event key, so the order
/// of a dispatch is the order in which handlers were registered. An
/// [`EventSubscription`](crate::EventSubscription) reports the identity it
/// owns so a host can correlate diagnostics with the registration it made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubscriptionId(u64);

impl SubscriptionId {
    pub(crate) fn allocate() -> Self {
        Self(NEXT_SUBSCRIPTION_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Returns the process-wide numeric form of this subscription identity.
    pub const fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SubscriptionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "subscription:{}", self.0)
    }
}
