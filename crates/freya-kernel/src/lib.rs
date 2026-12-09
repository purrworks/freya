//! The scoped plugin and service kernel shared by Freya hosts.
//!
//! This crate owns the mechanism that decides which implementations exist,
//! which services they provide and depend on, when their registrations become
//! visible, and how those registrations are revoked. It has no agent, app,
//! run, Lua, purr-kit or Tauri concepts; those capabilities are registered as
//! services by other layers.
//!
//! This slice implements the typed, scoped service registry:
//!
//! - kernel-owned [`ServiceId`], [`ScopeId`] and [`Generation`] identifiers;
//! - [`ServiceKey`] and [`ServiceHandle`] for type-safe registration and
//!   resolution;
//! - [`Scope`] trees with inherited, sibling-isolated and explicitly bridged
//!   visibility;
//! - duplicate rejection, explicit same-scope replacement and unregistration;
//! - cascade closure that revokes registrations and rejects further access;
//! - a single [`KernelError`] type with stable [`KernelErrorCode`] values.
//!
//! Plugin lifecycle, effects, dependency scheduling, live events,
//! diagnostics snapshots and the supervisor are deliberately not part of this
//! slice. Handles are value snapshots: there is no lease or asynchronous drain
//! yet.

mod error;
mod id;
mod scope;
mod service;

pub use error::{KernelError, KernelErrorCode};
pub use id::{Generation, ScopeId, ServiceId};
pub use scope::{Scope, ScopeVisibility};
pub use service::{ServiceHandle, ServiceKey};
