//! The scoped plugin and service kernel shared by Freya hosts.
//!
//! This crate owns the mechanism that decides which plugins exist, which
//! services they provide and depend on, when their registrations become
//! visible, and how those registrations are revoked. It has no agent, app,
//! run, Lua, purr-kit or Tauri concepts; those capabilities are registered as
//! services by other layers.
//!
//! The implemented slice provides:
//!
//! - kernel-owned [`PluginId`], [`OwnerId`], [`ScopeId`], [`ServiceId`] and
//!   [`Generation`] identifiers;
//! - a typed, scoped service registry with duplicate rejection, explicit
//!   replacement, bridges and cascade closure;
//! - [`ServiceLease`] and [`LeasedService`] so a drain can wait for active
//!   callers without blocking synchronous reads;
//! - [`Effect`] and [`EffectGroup`] with synchronous, idempotent revoke,
//!   asynchronous reverse-order drain and resumable cancellation;
//! - [`PluginDescriptor`] and the object-safe [`Plugin`] load/stop contract;
//! - transactional activation with a private child scope per activation,
//!   declared-provider publication, staged rollback and atomic `ACTIVE`
//!   commit;
//! - the [`PluginState`] lifecycle with explicit illegal-transition errors;
//! - a minimal [`Kernel`] supervisor with `mount`, cancellable `unload` /
//!   `reload`, pending-drain recovery and coordinated `shutdown`;
//! - [`Cancellation`], a waker-based cancellation token that lets a host
//!   deadline stop a drain wait without polling.
//!
//! Pending dependency scheduling, service waiters, live events, diagnostics
//! beyond drop-time drain records, dependent-plugin restart, drain deadlines
//! and hot-replacement policies beyond reload are deliberately outside this
//! slice. A required dependency that is absent fails the mount; it is not
//! queued. Drain has no timer because the kernel owns no executor; a supervisor
//! above it supplies a [`Cancellation`] when its own deadline expires.

mod cancel;
mod context;
mod effect;
mod error;
mod id;
mod kernel;
mod lifecycle;
mod plugin;
mod scope;
mod service;

pub use cancel::{Cancellation, CancellationWait};
pub use context::PluginContext;
pub use effect::{
    DrainFuture, DrainOutcome, DrainReport, Effect, EffectCleanupFuture, EffectGroup,
    EffectGroupState,
};
pub use error::{KernelError, KernelErrorCode};
pub use id::{Generation, OwnerId, PluginId, ScopeId, ServiceId};
pub use kernel::{
    Kernel, KernelDiagnostics, PluginHandle, PluginShutdownReport, ReloadOutcome, UnloadOutcome,
};
pub use lifecycle::PluginState;
pub use plugin::{Plugin, PluginDescriptor, PluginFuture, PluginVersion, ServiceDeclaration};
pub use scope::{Scope, ScopeVisibility};
pub use service::{LeasedService, ServiceHandle, ServiceKey, ServiceLease};
