//! Kernel-owned identifiers used by services, scopes and generations.
//!
//! The identifiers are opaque outside the kernel: callers receive them from
//! registration and scope operations rather than constructing them. Their
//! [`Display`](std::fmt::Display) forms are stable, prefixed and intended for
//! diagnostics.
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
    pub(crate) fn allocate() -> Self {
        Self(NEXT_GENERATION.fetch_add(1, Ordering::Relaxed))
    }
}

impl fmt::Display for Generation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "generation:{}", self.0)
    }
}
