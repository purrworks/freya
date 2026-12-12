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
//! - kernel-owned [`PluginId`], [`OwnerId`], [`ScopeId`], [`ServiceId`],
//!   [`Generation`], [`OperationId`], [`EventId`] and [`SubscriptionId`]
//!   identifiers;
//! - [`KernelName`], a shared name that borrows a `'static` literal or owns
//!   runtime text, so [`PluginId`], [`PluginVersion`],
//!   [`ServiceKey`], [`EventKey`] and every registry, graph and diagnostic key
//!   accept dynamically installed packages without leaking or interning names;
//! - a typed, scoped service registry with duplicate rejection, explicit
//!   replacement, bridges, cascade closure and a monotonic revision that
//!   reports every [`ServiceChange`];
//! - [`ServiceLease`] and [`LeasedService`] so a drain can wait for active
//!   callers without blocking synchronous reads;
//! - [`Effect`] and [`EffectGroup`] with synchronous, idempotent revoke,
//!   asynchronous reverse-order drain, resumable cancellation and concurrent
//!   drains that share one final report;
//! - [`PluginDescriptor`], the object-safe [`Plugin`] load/stop contract and
//!   [`PluginFactory`], which creates a fresh instance for every activation,
//!   retry, reload and restart;
//! - dependency scheduling: strong-cycle and self-dependency validation,
//!   [`PendingOperation`] records with [`PendingReason`] diagnostics, a
//!   revision-guarded waiter that is woken by registrations in the target
//!   scope tree, and rollback back to `PENDING` when a dependency disappears
//!   during load;
//! - provider policies: [`ProviderReplacePolicy`] and
//!   [`ProviderUnavailablePolicy`] decide whether a dependent keeps running,
//!   restarts, waits or deactivates when its provider changes;
//! - transactional activation with a private child scope under the target
//!   provider scope, declared-provider publication, staged rollback and atomic
//!   `ACTIVE` commit; [`ActivationHandle`] is the read-only commit and revoke
//!   view a plugin may keep after `Plugin::load` to stage its own projections;
//! - the [`PluginState`] lifecycle with explicit illegal-transition errors;
//! - [`KernelSnapshot`], a unified read-only diagnostics view of the scope
//!   tree, its services, plugin records, pending operations, pending drains,
//!   live subscriptions and the shutdown phase, captured under one commit
//!   boundary and safe to keep after the kernel moves on;
//! - a [`Kernel`] supervisor with root-scope `mount`, `unload` and `reload`
//!   conveniences plus target-scope `mount_in`, `unload_in`, `reload_in` and
//!   `cancel_pending_in`, cancellable and resumable drains, `settle_pending`,
//!   pending-drain recovery and a repeatable `shutdown` that blocks new
//!   operations and waits for another incomplete shutdown;
//! - panic isolation for plugin factories, load and stop hooks and event
//!   handlers, reported as [`KernelErrorCode::PluginPanicked`] or
//!   [`KernelErrorCode::EventHandlerPanicked`] without retaining the payload,
//!   and a handler-requested owner unload that runs after the handler lease is
//!   released;
//! - typed, scoped live events: [`EventKey`] fixes the name, payload type and
//!   [`DispatchMode`] of an event, [`EventEnvelope`] carries identity, scope,
//!   owner, sequence and [`EventTrace`], and `notify`, `transform` and
//!   `intercept` handlers run sequentially in subscription order;
//! - subscription ownership: a subscription is staged during load, published
//!   by the same commit that publishes services, revoked with its effect group
//!   or by dropping its [`EventSubscription`], and drained through a handler
//!   lease that never claims cleanup while a handler still runs;
//! - [`Cancellation`], a waker-based cancellation token with one cleanable
//!   registration per concurrent waiter, so a host deadline can stop a drain
//!   wait without polling.
//!
//! Live events are not durable events: a handler is not a projection fold and
//! the kernel never persists a payload. There is no executor, clock or worker
//! thread here either. [`Kernel::mount`] / [`Kernel::mount_in`] and
//! [`Kernel::reload`] / [`Kernel::reload_in`] drive the operation their caller
//! asked for; [`Kernel::settle_pending`] drives the
//! dependency-driven restarts that no caller owns. Drain and shutdown have no
//! timer because the kernel owns no executor; a supervisor above it supplies a
//! [`Cancellation`] when its own deadline expires.

mod cancel;
mod context;
mod dependency;
mod diagnostics;
mod effect;
mod error;
mod event;
mod id;
mod kernel;
mod lifecycle;
mod plugin;
mod scope;
mod service;
mod unwind;

pub use cancel::{Cancellation, CancellationWait};
pub use context::PluginContext;
pub use dependency::{
    DependencyStep, OperationKind, PendingDependency, PendingOperation, PendingReason,
};
pub use diagnostics::{
    CurrentGenerationSnapshot, EventSnapshot, EventSubscriptionSnapshot, KernelSnapshot,
    OperationSnapshot, PendingDrainOrigin, PendingDrainSnapshot, PluginBlockReason, PluginSnapshot,
    RequirementSnapshot, RequirementStatus, ScopeSnapshot, ServiceSnapshot, ShutdownSnapshot,
    ShutdownStage,
};
pub use effect::{
    DrainFuture, DrainOutcome, DrainReport, Effect, EffectCleanupFuture, EffectGroup,
    EffectGroupState,
};
pub use error::{KernelError, KernelErrorCode, PanicStage};
pub use event::{
    DispatchMode, EventDiagnostics, EventEnvelope, EventHandlerContext, EventKey, EventPathNode,
    EventReport, EventSpec, EventSubscription, EventTrace, InterceptDecision,
    InterceptHandlerFuture, NotifyHandlerFuture, ObserverErrorPolicy, ReentrancyPolicy,
    SubscriptionScope, TransformHandlerFuture, DEFAULT_MAX_EVENT_DEPTH,
};
pub use id::{
    EventId, Generation, KernelName, OperationId, OwnerId, PluginId, ScopeId, ServiceId,
    SubscriptionId,
};
pub use kernel::{
    Kernel, KernelDiagnostics, PluginHandle, PluginShutdownReport, ReloadOutcome, SettlementReport,
    UnloadOutcome,
};
pub use lifecycle::{ActivationHandle, PluginState};
pub use plugin::{
    Plugin, PluginDescriptor, PluginFactory, PluginFactoryFn, PluginFuture, PluginVersion,
    ProviderReplacePolicy, ProviderUnavailablePolicy, ServiceDeclaration,
};
pub use scope::{Scope, ScopeVisibility, ServiceChange, ServiceChangeKind};
pub use service::{LeasedService, ServiceHandle, ServiceKey, ServiceLease};
