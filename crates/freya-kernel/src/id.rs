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

use std::borrow::Borrow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static NEXT_SCOPE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SERVICE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_OPERATION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_EVENT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SUBSCRIPTION_ID: AtomicU64 = AtomicU64::new(1);

/// A shared kernel name that can borrow a static literal or own dynamic text.
///
/// Service, event, plugin and version identities are names. Built-in Rust
/// plugins can keep the zero-allocation [`KernelName::new`] form, while a
/// dynamically installed package creates an owned name from a [`String`] or
/// an [`Arc<str>`] without leaking or interning it. Equality, ordering and
/// hashing compare the text only, so a static and an owned name with the same
/// spelling are the same identity.
#[derive(Clone)]
pub struct KernelName(NameInner);

#[derive(Clone)]
enum NameInner {
    Static(&'static str),
    Shared(Arc<str>),
}

impl KernelName {
    /// Creates a name from a `'static` literal without allocating.
    pub const fn new(name: &'static str) -> Self {
        Self(NameInner::Static(name))
    }

    /// Creates a name that owns dynamically produced text.
    pub fn from_string(name: String) -> Self {
        Self(NameInner::Shared(Arc::from(name)))
    }

    /// Creates a name that shares dynamically produced text.
    pub fn from_arc(name: Arc<str>) -> Self {
        Self(NameInner::Shared(name))
    }

    /// Returns the name text.
    pub fn as_str(&self) -> &str {
        match &self.0 {
            NameInner::Static(name) => name,
            NameInner::Shared(name) => name,
        }
    }
}

impl From<&str> for KernelName {
    fn from(name: &str) -> Self {
        Self::from_string(name.to_owned())
    }
}

impl From<String> for KernelName {
    fn from(name: String) -> Self {
        Self::from_string(name)
    }
}

impl From<Arc<str>> for KernelName {
    fn from(name: Arc<str>) -> Self {
        Self::from_arc(name)
    }
}

impl From<Box<str>> for KernelName {
    fn from(name: Box<str>) -> Self {
        Self::from_string(String::from(name))
    }
}

impl Borrow<str> for KernelName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for KernelName {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for KernelName {}

impl PartialOrd for KernelName {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KernelName {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for KernelName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Debug for KernelName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("KernelName")
            .field(&self.as_str())
            .finish()
    }
}

impl fmt::Display for KernelName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The stable identity of one plugin in one provider scope.
///
/// A plugin ID is a name chosen by the package that ships the plugin. It is
/// not allocated by the kernel and does not change across a reload. The same
/// name may be mounted independently in isolated provider scopes; duplicate
/// detection is scoped by the target provider scope as well as this name.
///
/// A static literal uses [`PluginId::new`]. A dynamically installed package
/// uses [`PluginId::from_name`], [`PluginId::from_string`] or
/// [`PluginId::from_arc`]; no leak or `'static` promotion is required.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginId(KernelName);

impl PluginId {
    /// Creates a plugin identity from a `'static` package name.
    ///
    /// Names should be unique within one provider scope and stable across
    /// process restarts, for example `"freya.runtime.event_log"`.
    pub const fn new(name: &'static str) -> Self {
        Self(KernelName::new(name))
    }

    /// Creates a plugin identity from any name representation.
    pub fn from_name(name: impl Into<KernelName>) -> Self {
        Self(name.into())
    }

    /// Creates a plugin identity from dynamically produced text.
    pub fn from_string(name: String) -> Self {
        Self(KernelName::from_string(name))
    }

    /// Creates a plugin identity from shared dynamic text.
    pub fn from_arc(name: Arc<str>) -> Self {
        Self(KernelName::from_arc(name))
    }

    /// Returns the stable plugin name.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl From<&str> for PluginId {
    fn from(name: &str) -> Self {
        Self::from_name(name)
    }
}

impl From<String> for PluginId {
    fn from(name: String) -> Self {
        Self::from_string(name)
    }
}

impl From<Arc<str>> for PluginId {
    fn from(name: Arc<str>) -> Self {
        Self::from_arc(name)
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
