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
//! - [`Effect`] and [`EffectGroup`] with synchronous, idempotent revoke and
//!   asynchronous, reverse-order drain that collects every cleanup failure;
//! - [`PluginDescriptor`] and the object-safe [`Plugin`] load/stop contract;
//! - transactional activation with a staged registry, atomic publication and
//!   rollback to `FAILED` on any failure;
//! - the [`PluginState`] lifecycle with explicit illegal-transition errors;
//! - a minimal [`Kernel`] supervisor with `mount`, `unload` and `reload`.
//!
//! Pending dependency scheduling, service waiters, live events, diagnostics
//! snapshots, dependent-plugin restart, drain deadlines and hot-replacement
//! policies beyond reload are deliberately outside this slice. A required
//! dependency that is absent fails the mount; it is not queued. Drain has no
//! timer because the kernel owns no executor; the supervisor above it must
//! enforce a timeout.

mod context;
mod effect;
mod error;
mod id;
mod kernel;
mod lifecycle;
mod plugin;
mod scope;
mod service;

pub use context::PluginContext;
pub use effect::{DrainReport, Effect, EffectCleanupFuture, EffectGroup, EffectGroupState};
pub use error::{KernelError, KernelErrorCode};
pub use id::{Generation, OwnerId, PluginId, ScopeId, ServiceId};
pub use kernel::{Kernel, PluginHandle, ReloadOutcome, UnloadOutcome};
pub use lifecycle::PluginState;
pub use plugin::{Plugin, PluginDescriptor, PluginFuture, PluginVersion, ServiceDeclaration};
pub use scope::{Scope, ScopeVisibility};
pub use service::{LeasedService, ServiceHandle, ServiceKey, ServiceLease};
