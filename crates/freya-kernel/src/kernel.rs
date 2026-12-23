//! The kernel supervisor: dependency scheduling, transactional activation and
//! the live-event registry.
//!
//! The supervisor owns the root provider scope, the event registry and one
//! record per `(provider scope, plugin id)` pair. It serializes state-changing commits with a short mutex,
//! but never holds that mutex across [`Plugin::load`](crate::Plugin::load), the
//! stop hook, event handlers or effect drain. Load futures run outside the
//! commit lock and publish their staged registrations through one atomic
//! commit.
//!
//! # Scope layout
//!
//! Every activation owns a private child scope of its target provider scope.
//! Services registered through
//! [`PluginContext::register_private`](crate::PluginContext::register_private)
//! stay in that child scope, so two plugins may use the same private name
//! without conflict and sibling isolation keeps them apart. Services declared
//! in [`PluginDescriptor::provides`](crate::PluginDescriptor::provides) and
//! registered through [`PluginContext::register`](crate::PluginContext::register)
//! are published to that target provider scope. Event subscriptions made during
//! load are staged and published by the same commit.
//!
//! # Dependency scheduling
//!
//! A mount validates the plugin's declarations before creating an instance: a
//! self-dependency, a strong cycle, a type clash and a provider hidden by scope
//! isolation fail immediately, while a required service that is simply absent
//! leaves the operation `PENDING`. A pending operation registers one watch on
//! the scope tree, so a registration through a plugin and a direct
//! [`Scope::register`] both wake it without polling. A record has at most one
//! operation, and an operation publishes only while its identity, generation
//! and record are still the current ones.
//!
//! A reload or restart keeps the previous generation active while the new one
//! waits, so dependents never observe a gap. A provider change is reconciled
//! from the dependent's descriptor policy: a compatible replacement either
//! keeps it or restarts it, and a missing provider either pends it or
//! deactivates it. Optional injections take part in none of that.
//!
//! The kernel has no executor. [`Kernel::mount`] and [`Kernel::reload`] drive
//! the operation the caller asked for, and every call settles the operations
//! that became ready as a consequence. A host that changes services directly,
//! or that observes provider recovery outside a kernel call, calls
//! [`Kernel::settle_pending`] to drive the remaining background restarts.
//!
//! # Reload, cancellation and shutdown
//!
//! [`Kernel::reload_with_cancellation`] and
//! [`Kernel::unload_with_cancellation`] accept an optional
//! [`Cancellation`](crate::Cancellation). Cancelling while the replaced effect
//! group still waits for leases returns
//! [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
//! with the still-active lease count, keeps the new generation active (or the
//! unload record `UNLOADING`), and records the revoked group in the kernel's
//! pending drains. [`Kernel::drain_pending`] finishes them once the leases are
//! released.
//!
//! The recovery entries are cancellable as well:
//! [`Kernel::drain_pending_with_cancellation`],
//! [`Kernel::settle_pending_with_cancellation`] and
//! [`Kernel::shutdown_with_cancellation`]. A cancelled recovery keeps the
//! remaining revoked groups, returns
//! [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
//! with the live lease count and lets a later call resume from the same
//! position. No cleanup callback is skipped or run twice.
//!
//! [`Kernel::shutdown`] stops new mounts, subscriptions and emits, cancels
//! every pending operation, wakes every waiter, then revokes, stops, drains and
//! closes the provider scope. A second call waits while the first is still
//! stopping or draining; it returns an empty report only after shutdown really
//! completed. A cancelled shutdown keeps its remaining activations in the
//! kernel and can be resumed by another shutdown or finished by
//! [`Kernel::drain_pending`]. `Drop` is only a synchronous safety net; it
//! revokes remaining groups and records a
//! [`KernelErrorCode::DrainSkipped`](crate::KernelErrorCode::DrainSkipped)
//! diagnostic per group, exposed through [`Kernel::diagnostics`].
//!
//! # Panic isolation
//!
//! [`PluginFactory::create`](crate::PluginFactory::create),
//! [`Plugin::load`](crate::Plugin::load), [`Plugin::stop`](crate::Plugin::stop)
//! and every event handler run inside [`std::panic::catch_unwind`]. A panic
//! becomes [`KernelErrorCode::PluginPanicked`](crate::KernelErrorCode::PluginPanicked)
//! or [`KernelErrorCode::EventHandlerPanicked`](crate::KernelErrorCode::EventHandlerPanicked);
//! the payload is discarded, so it cannot leak caller data into an error or a
//! diagnostic. A failed load and a failed reload keep the transactional
//! guarantees above; a failed stop is recorded and drain continues; a
//! transform or intercept panic stops the chain and fails closed.
//!
//! # Handler-requested unload
//!
//! A handler that unloads its own owner synchronously would wait for the
//! handler lease it still holds and deadlock. The supported path
//! is [`EventHandlerContext::request_owner_unload`], which only queues the
//! request; [`Kernel::emit`] and [`Kernel::settle_pending`] perform the unload
//! after the dispatch returns and the handler lease is released. Calling
//! [`Kernel::unload`] on the caller's own active owner from inside a handler is
//! explicitly unsupported.
//!
//! # Drain deadlines
//!
//! This kernel has no executor and no timer. It awaits effect drain but does
//! not impose a timeout. A supervisor that needs a deadline cancels the
//! [`Cancellation`](crate::Cancellation) it passed in; the kernel reports the
//! result rather than inventing a clock.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use crate::cancel::Cancellation;
use crate::dependency::{
    validate_strong_graph, OperationKind, PendingDependency, PendingOperation, PendingReason,
};
use crate::diagnostics::KernelSnapshot;
use crate::effect::{DrainOutcome, DrainReport, EffectGroup};
use crate::error::{KernelError, PanicStage};
use crate::event::{
    Emitter, EventDiagnostics, EventEnvelope, EventHandlerContext, EventKey, EventRegistry,
    EventReport, EventSubscription, HandlerLiveness, HandlerUnloadRequest, InterceptHandlerFuture,
    NotifyHandlerFuture, SubscriptionScope, TransformHandlerFuture,
};
use crate::id::{Generation, KernelName, OperationId, OwnerId, PluginId, ScopeId};
use crate::lifecycle::{self, Activation, ActivationToken, PluginState};
use crate::plugin::{
    Plugin, PluginDescriptor, PluginFactory, PluginVersion, ProviderReplacePolicy,
    ProviderUnavailablePolicy, ServiceDeclaration,
};
use crate::scope::{Scope, WatchShared};
use crate::service::{LeasedService, ServiceHandle, ServiceKey};
use crate::unwind::catch_sync;

/// The number of reconciliation rounds one settle pass may run.
///
/// A pass moves forward only by completing an operation or revoking an
/// activation, and the strong dependency graph is acyclic, so a correct pass
/// terminates well before this bound. The bound exists so a graph bug cannot
/// turn a settle pass into an endless loop: the pass stops and leaves the
/// remaining operations pending, where diagnostics report them.
const MAX_SETTLE_ROUNDS: usize = 64;

/// The kernel supervisor.
///
/// Cloning a kernel shares the same provider scope, plugin records, event
/// registry, pending drains and diagnostics. All state-changing operations
/// commit serially through the same supervisor state; a clone is a handle, not
/// a second kernel.
///
/// # Drop
///
/// Dropping the last kernel handle cancels pending operations, revokes every
/// remaining effect group synchronously, closes every plugin scope and the
/// provider scope so no service stays silently visible, and records a
/// `DRAIN_SKIPPED` diagnostic per revoked group. `Drop` cannot await, so stop
/// hooks and asynchronous drain are not run on this path. Hosts that need
/// those phases call [`Kernel::shutdown`] before dropping the kernel.
///
/// A kernel handle is not a general-purpose reentrancy escape hatch: plugin
/// and handler code runs inside the kernel's call, and blocking that call on
/// an unload of its own activation can deadlock on the lease it still holds.
/// Event handlers must use
/// [`EventHandlerContext::request_owner_unload`](crate::EventHandlerContext::request_owner_unload)
/// instead.
pub struct Kernel {
    inner: Arc<KernelInner>,
}

impl Kernel {
    /// Creates a kernel with an empty root provider scope and event registry.
    pub fn new() -> Self {
        let scope = Scope::new_root();
        let inner = Arc::new(KernelInner {
            scope: scope.clone(),
            events: Arc::new(EventRegistry::new()),
            commit: Mutex::new(()),
            plugins: Mutex::new(BTreeMap::new()),
            resolved_declarations: Mutex::new(BTreeMap::new()),
            hooked_scopes: Mutex::new(BTreeSet::new()),
            pending_drains: Mutex::new(Vec::new()),
            diagnostics: Arc::new(KernelDiagnosticsInner::new()),
            shutdown_complete: AtomicBool::new(false),
            shutdown_started: AtomicBool::new(false),
            shutdown: Mutex::new(ShutdownState::default()),
            shutdown_next_waiter: AtomicU64::new(1),
        });

        let weak = Arc::downgrade(&inner);
        let root = scope.id();
        scope.add_close_hook(move |closed| {
            if let Some(inner) = weak.upgrade() {
                inner.cleanup_scope(closed, closed == root);
            }
        });

        Self { inner }
    }

    /// Returns the kernel provider scope.
    ///
    /// The scope is the public, observable service set. Hosts use it to
    /// resolve published services and to verify that a failed load left no
    /// registration behind. A plugin's private child scope is discoverable
    /// through [`Scope::find_scope`] by the ID reported from its context, but
    /// the provider scope does not expose plugin records, effect groups or
    /// load futures.
    pub fn scope(&self) -> &Scope {
        &self.inner.scope
    }

    /// Returns a diagnostics handle that remains readable after the kernel is
    /// dropped.
    ///
    /// The handle is a clone of the kernel's shared diagnostic state, so a
    /// host or test can observe whether a kernel was dropped without
    /// [`Kernel::shutdown`] and which drains were skipped.
    pub fn diagnostics(&self) -> KernelDiagnostics {
        KernelDiagnostics {
            inner: Arc::clone(&self.inner.diagnostics),
        }
    }

    /// Returns the number of revoked effect groups still waiting for their
    /// leases to drain.
    ///
    /// A group enters this list when a cancellable reload, unload or
    /// dependency cascade is cancelled during drain, or when closing a
    /// provider scope synchronously revokes an activation. A scope close
    /// cannot await, so its revoked groups wait here for
    /// [`Kernel::drain_pending`], which removes entries once their cleanups
    /// complete.
    pub fn pending_drain_count(&self) -> usize {
        lock(&self.inner.pending_drains).len()
    }

    /// Returns every operation that has not published yet.
    ///
    /// The snapshot is read-only and never runs plugin code. It reports the
    /// operation kind, generation, state, the missing required declarations
    /// with their [`PendingReason`] and the scope revision the snapshot was
    /// taken at.
    pub fn pending_operations(&self) -> Vec<PendingOperation> {
        let plugins = lock(&self.inner.plugins);
        let revision = self.inner.scope.index().revision();
        let mut pending = Vec::new();
        for (key, record) in plugins.iter() {
            let operation = match record.operation.as_ref() {
                Some(operation) => operation,
                None => continue,
            };
            let missing = self
                .inner
                .scope
                .find_scope(key.0)
                .ok()
                .and_then(|scope| {
                    self.missing_required(
                        &plugins,
                        &scope,
                        &operation.descriptor,
                        operation.excluded_owner,
                        true,
                    )
                    .ok()
                })
                .unwrap_or_else(|| operation.missing.clone());
            pending.push(PendingOperation::new(
                key.1.clone(),
                key.0,
                operation.id,
                operation.kind,
                operation.generation,
                operation.state,
                missing,
                revision,
            ));
        }
        pending
    }

    /// Returns pending operations whose target provider scope is `target`.
    ///
    /// An empty vector is returned for a live scope with no pending work. A
    /// scope from another kernel tree or a closed scope returns
    /// [`KernelErrorCode::ScopeNotFound`](crate::KernelErrorCode::ScopeNotFound).
    pub fn pending_operations_in(
        &self,
        target: ScopeId,
    ) -> Result<Vec<PendingOperation>, KernelError> {
        let scope = self.inner.scope.find_scope(target)?;
        Ok(self
            .pending_operations()
            .into_iter()
            .filter(|operation| operation.scope_id() == scope.id())
            .collect())
    }

    /// Resolves a published service snapshot.
    pub fn resolve<T>(&self, key: ServiceKey<T>) -> Result<ServiceHandle<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.inner.scope.resolve(key)
    }

    /// Resolves a published service snapshot together with a lease.
    pub fn resolve_leased<T>(&self, key: ServiceKey<T>) -> Result<LeasedService<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.inner.scope.resolve_leased(key)
    }

    /// Returns the current lifecycle state for `plugin` in the root scope.
    pub fn plugin_state<P>(&self, plugin: P) -> Option<PluginState>
    where
        P: Borrow<PluginId>,
    {
        self.plugin_state_in(self.inner.scope.id(), plugin)
    }

    /// Returns the current lifecycle state for `plugin` in `target`.
    ///
    /// The same plugin name may be mounted independently in several isolated
    /// provider scopes; this lookup selects exactly one target. A foreign or
    /// closed target scope returns `None`, like a missing record.
    pub fn plugin_state_in<P>(&self, target: ScopeId, plugin: P) -> Option<PluginState>
    where
        P: Borrow<PluginId>,
    {
        let _scope = self.inner.scope.find_scope(target).ok()?;
        lock(&self.inner.plugins)
            .get(&(target, plugin.borrow().clone()))
            .map(PluginRecord::record_state)
    }

    /// Returns a value snapshot of the current plugin activation in the root
    /// scope.
    pub fn plugin_handle<P>(&self, plugin: P) -> Option<PluginHandle>
    where
        P: Borrow<PluginId>,
    {
        self.plugin_handle_in(self.inner.scope.id(), plugin)
    }

    /// Returns a value snapshot of the current plugin activation in `target`.
    ///
    /// A foreign or closed target scope returns `None`. The snapshot reports
    /// the target provider scope through [`PluginHandle::scope_id`].
    pub fn plugin_handle_in<P>(&self, target: ScopeId, plugin: P) -> Option<PluginHandle>
    where
        P: Borrow<PluginId>,
    {
        let _scope = self.inner.scope.find_scope(target).ok()?;
        lock(&self.inner.plugins)
            .get(&(target, plugin.borrow().clone()))
            .map(PluginRecord::handle)
    }

    /// Returns a snapshot of the event registry counters.
    pub fn event_diagnostics(&self) -> EventDiagnostics {
        self.inner.events.diagnostics()
    }

    /// Returns one consistent, read-only diagnostics snapshot.
    ///
    /// The snapshot combines the scope tree and its services, every plugin
    /// record with its current generation and pending operation, every revoked
    /// effect group still waiting for a drain, the event registry and the
    /// shutdown phase. Plugin records and operations are captured under the
    /// kernel's commit lock, so a record never contributes two generations to
    /// one snapshot.
    ///
    /// The returned value owns its data: it holds no kernel lock, no plugin
    /// record and no service or event payload, and it stays readable while the
    /// kernel continues to mount, reload and unload. The capture never runs
    /// plugin code, an event handler or an effect cleanup.
    ///
    /// This entry does not replace the narrower diagnostics entries:
    /// [`Kernel::pending_operations`], [`Kernel::plugin_handle`],
    /// [`Kernel::plugin_state`], [`Kernel::event_diagnostics`],
    /// [`Kernel::pending_drain_count`] and [`Kernel::diagnostics`] keep their
    /// existing contracts.
    pub fn snapshot(&self) -> KernelSnapshot {
        KernelSnapshot::capture(&self.inner)
    }

    /// Subscribes a notify handler at `target` scope.
    ///
    /// A host subscription has no owning activation; it is closed by
    /// [`EventSubscription::close`], by dropping the handle or by closing the
    /// scope it is anchored at.
    pub fn subscribe_notify<T, F>(
        &self,
        key: EventKey<T>,
        target: SubscriptionScope,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> NotifyHandlerFuture + Send + Sync + 'static,
    {
        let scope = self.event_scope(target)?;
        self.inner.events.subscribe_notify(
            key,
            &scope,
            target,
            None,
            None,
            true,
            HandlerLiveness::host(),
            handler,
        )
    }

    /// Subscribes a transform handler at `target` scope.
    pub fn subscribe_transform<T, F>(
        &self,
        key: EventKey<T>,
        target: SubscriptionScope,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> TransformHandlerFuture<T>
            + Send
            + Sync
            + 'static,
    {
        let scope = self.event_scope(target)?;
        self.inner.events.subscribe_transform(
            key,
            &scope,
            target,
            None,
            None,
            true,
            HandlerLiveness::host(),
            handler,
        )
    }

    /// Subscribes an intercept handler at `target` scope.
    pub fn subscribe_intercept<T, F>(
        &self,
        key: EventKey<T>,
        target: SubscriptionScope,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> InterceptHandlerFuture<T>
            + Send
            + Sync
            + 'static,
    {
        let scope = self.event_scope(target)?;
        self.inner.events.subscribe_intercept(
            key,
            &scope,
            target,
            None,
            None,
            true,
            HandlerLiveness::host(),
            handler,
        )
    }

    /// Emits a host event in `target` scope.
    pub async fn emit<T: Send + Sync + 'static>(
        &self,
        key: EventKey<T>,
        target: ScopeId,
        payload: Arc<T>,
    ) -> Result<EventReport<T>, KernelError> {
        self.emit_with_cancellation(key, target, payload, None)
            .await
    }

    /// Emits a host event with an optional dispatch cancellation.
    ///
    /// Cancellation is observed between handlers. A handler that is already
    /// running is not interrupted; it cooperates through the
    /// [`EventHandlerContext`] it received.
    pub async fn emit_with_cancellation<T: Send + Sync + 'static>(
        &self,
        key: EventKey<T>,
        target: ScopeId,
        payload: Arc<T>,
        cancellation: Option<&Cancellation>,
    ) -> Result<EventReport<T>, KernelError> {
        let scope = self.inner.scope.find_scope(target)?;
        let result = self
            .inner
            .events
            .dispatch(
                key,
                Emitter::host(scope),
                payload,
                None,
                cancellation.cloned(),
            )
            .await;
        self.run_handler_unload_requests().await;
        result
    }

    fn event_scope(&self, target: SubscriptionScope) -> Result<Scope, KernelError> {
        self.inner.scope.find_scope(target.anchor())
    }

    /// Mounts one plugin into the kernel root provider scope.
    ///
    /// This is the convenience entry for a kernel-wide plugin. Use
    /// [`Kernel::mount_in`] to deploy the same plugin identity into a
    /// child app or instance scope. Dropping the returned future cancels the
    /// operation it started, exactly as for [`Kernel::mount_in`].
    pub async fn mount(
        &self,
        factory: Arc<dyn PluginFactory>,
    ) -> Result<PluginHandle, KernelError> {
        self.mount_in(self.inner.scope.id(), factory).await
    }

    /// Mounts one plugin into the provider scope `target`.
    ///
    /// The target must be a live scope in this kernel's scope tree. A closed
    /// scope, or a scope belonging to another kernel, fails with
    /// [`KernelErrorCode::ScopeNotFound`](crate::KernelErrorCode::ScopeNotFound)
    /// before any plugin instance is created. Each activation still creates
    /// its own private child scope under `target`.
    ///
    /// The descriptor is validated against the plugins visible from `target`
    /// and the operation record is committed under `(target, plugin id)`
    /// before any plugin instance exists. The same plugin identity may
    /// therefore be mounted independently in isolated scopes. A missing
    /// required service leaves the operation pending; a declaration that can
    /// never be satisfied, such as a self-dependency, a strong cycle, a type
    /// clash or a provider outside the target's visibility, fails immediately
    /// with the corresponding stable code.
    ///
    /// Each load attempt calls [`PluginFactory::create`], so a retry after a
    /// dependency vanished during load never reuses the loaded instance. A load
    /// failure rolls the staged registrations back and leaves the record
    /// `FAILED`; it is not retried automatically.
    ///
    /// A duplicate [`PluginId`] in the same target fails with
    /// [`KernelErrorCode::DuplicatePlugin`](crate::KernelErrorCode::DuplicatePlugin).
    /// A cancelled pending mount fails with
    /// [`KernelErrorCode::OperationCancelled`](crate::KernelErrorCode::OperationCancelled)
    /// and removes the record.
    ///
    /// The record owns a handle to its target provider scope, so dropping the
    /// caller's scope handle does not detach the record from parent close
    /// cleanup. Dropping the returned future cancels the operation it owns;
    /// a pending mount is removed and a load that was already polled cannot
    /// publish afterwards. The kernel does not claim to interrupt work a
    /// plugin started outside its load future.
    pub async fn mount_in(
        &self,
        target: ScopeId,
        factory: Arc<dyn PluginFactory>,
    ) -> Result<PluginHandle, KernelError> {
        let provider = self.provider_scope(target)?;
        self.ensure_scope_hook(&provider)?;
        let plugin_id = factory.descriptor().id();
        let key = (provider.id(), plugin_id.clone());
        let operation = self.begin_operation(&provider, factory, OperationKind::Mount)?;
        let mut caller = CallerOperation::new(self, key.clone(), operation);
        let result = self.drive_operation(key, operation, DriveMode::Wait).await;
        caller.disarm();
        let _result = result?;
        let _settled = self.settle_pending().await;
        match self.plugin_handle_in(target, &plugin_id) {
            Some(handle) => Ok(handle),
            None => Err(KernelError::internal_state(
                "a completed mount left no plugin record",
            )),
        }
    }

    /// Cancels the pending operation of `plugin` in the root scope without
    /// touching a published activation.
    pub fn cancel_pending<P>(&self, plugin: P) -> bool
    where
        P: Borrow<PluginId>,
    {
        self.cancel_pending_in(self.inner.scope.id(), plugin)
    }

    /// Cancels the pending operation of `plugin` in `target`.
    ///
    /// A waiting [`Kernel::mount_in`] or [`Kernel::reload_in`] future is woken
    /// and returns
    /// [`KernelErrorCode::OperationCancelled`](crate::KernelErrorCode::OperationCancelled).
    /// Cancelling a pending mount removes its record because the plugin never
    /// became active; cancelling a pending reload or restart leaves the
    /// current generation serving. Returns whether an operation was
    /// cancelled. A foreign or closed target scope has no record and returns
    /// `false`.
    pub fn cancel_pending_in<P>(&self, target: ScopeId, plugin: P) -> bool
    where
        P: Borrow<PluginId>,
    {
        let key = (target, plugin.borrow().clone());
        self.inner.cancel_operation(&key, None)
    }

    /// Unloads one plugin from the root provider scope.
    ///
    /// A convenience wrapper over [`Kernel::unload_in`]. It has the same
    /// reentrancy rule: a handler must not unload the activation it belongs to
    /// synchronously; it requests that through
    /// [`EventHandlerContext::request_owner_unload`](crate::EventHandlerContext::request_owner_unload)
    /// instead.
    pub async fn unload<P>(&self, plugin: P) -> Result<Option<UnloadOutcome>, KernelError>
    where
        P: Borrow<PluginId>,
    {
        let plugin = plugin.borrow().clone();
        self.unload_with_cancellation(plugin, None).await
    }

    /// Unloads one plugin from `target`.
    ///
    /// Unload cancels the target scope's pending operation, revokes the
    /// plugin's registrations synchronously, closes its private scope, calls
    /// the optional stop hook, drains every effect and then removes the
    /// record. A pending operation without a current activation is cancelled
    /// and removed without running a stop hook. A cleanup failure is reported
    /// in the returned [`UnloadOutcome`]; it does not prevent the record from
    /// being removed.
    ///
    /// Unloading an absent or already disposed plugin is idempotent and
    /// returns `Ok(None)`. A foreign or closed target scope returns
    /// [`KernelErrorCode::ScopeNotFound`](crate::KernelErrorCode::ScopeNotFound).
    ///
    /// # Reentrancy
    ///
    /// Calling this for the activation whose event handler is currently
    /// running is not supported. The drain waits for the handler lease that
    /// the caller still holds, so the only possible outcome is a self-deadlock.
    /// A handler must call
    /// [`EventHandlerContext::request_owner_unload`](crate::EventHandlerContext::request_owner_unload)
    /// and let the kernel run this operation after the lease is released.
    pub async fn unload_in<P>(
        &self,
        target: ScopeId,
        plugin: P,
    ) -> Result<Option<UnloadOutcome>, KernelError>
    where
        P: Borrow<PluginId>,
    {
        let plugin = plugin.borrow().clone();
        self.unload_in_with_cancellation(target, plugin, None).await
    }

    /// Unloads one plugin from the root provider scope with an optional
    /// cancellation signal.
    ///
    /// A handler must not call this for its own activation synchronously; see
    /// [`Kernel::unload_in`] for the supported request path.
    pub async fn unload_with_cancellation<P>(
        &self,
        plugin: P,
        cancellation: Option<&Cancellation>,
    ) -> Result<Option<UnloadOutcome>, KernelError>
    where
        P: Borrow<PluginId>,
    {
        let plugin = plugin.borrow().clone();
        self.unload_in_with_cancellation(self.inner.scope.id(), plugin, cancellation)
            .await
    }

    /// Unloads one plugin from `target` with an optional cancellation signal.
    ///
    /// If `cancellation` is signalled while the revoked effect group still
    /// waits for active leases, the call stops waiting and returns
    /// [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
    /// with the active lease count. The plugin is already revoked and its
    /// private scope is closed; the record stays `UNLOADING` until
    /// [`Kernel::drain_pending`] completes the remaining cleanup and removes
    /// it.
    pub async fn unload_in_with_cancellation(
        &self,
        target: ScopeId,
        plugin: PluginId,
        cancellation: Option<&Cancellation>,
    ) -> Result<Option<UnloadOutcome>, KernelError> {
        let _target = self.provider_scope(target)?;
        let key = (target, plugin.clone());
        enum UnloadPlan {
            Nothing,
            CancelledPending {
                generation: Generation,
                watch: Option<Arc<WatchShared>>,
            },
            Draining {
                activation: CurrentActivation,
                watch: Option<Arc<WatchShared>>,
            },
        }

        let plan = {
            let _commit = lock(&self.inner.commit);
            let mut plugins = lock(&self.inner.plugins);
            let record = match plugins.get_mut(&key) {
                Some(record) => record,
                None => return Ok(None),
            };

            let watch = record
                .operation
                .take()
                .and_then(|operation| operation.watch);
            if record.current.is_none() {
                let generation = record.generation;
                let _removed = plugins.remove(&key);
                UnloadPlan::CancelledPending { generation, watch }
            } else if record.state == PluginState::Unloading {
                UnloadPlan::Nothing
            } else {
                let mut state = record.state;
                state.transition_to(PluginState::Unloading, plugin.clone())?;
                record.state = state;
                match record.current.take() {
                    Some(activation) => UnloadPlan::Draining { activation, watch },
                    None => {
                        return Err(KernelError::internal_state(
                            "an unloading plugin record lost its activation",
                        ));
                    }
                }
            }
        };

        match plan {
            UnloadPlan::Nothing => Ok(None),
            UnloadPlan::CancelledPending { generation, watch } => {
                if let Some(watch) = watch {
                    watch.cancel();
                }
                let _settled = self.settle_pending().await;
                Ok(Some(UnloadOutcome {
                    scope_id: target,
                    plugin,
                    generation,
                    report: None,
                }))
            }
            UnloadPlan::Draining { activation, watch } => {
                if let Some(watch) = watch {
                    watch.cancel();
                }
                let outcome = match self
                    .drain_activation(key, activation, cancellation, Vec::new())
                    .await
                {
                    Ok(report) => UnloadOutcome {
                        scope_id: target,
                        plugin,
                        generation: report.generation(),
                        report: Some(report),
                    },
                    Err(error) => {
                        let _settled = self.settle_pending().await;
                        return Err(error);
                    }
                };
                self.finish_unload((target, outcome.plugin.clone()));
                let _settled = self.settle_pending().await;
                Ok(Some(outcome))
            }
        }
    }

    /// Reloads one plugin in the kernel root provider scope.
    ///
    /// A convenience wrapper over [`Kernel::reload_in`].
    pub async fn reload(
        &self,
        factory: Arc<dyn PluginFactory>,
    ) -> Result<ReloadOutcome, KernelError> {
        self.reload_with_cancellation(factory, None).await
    }

    /// Reloads one plugin from a fresh instance in `target`.
    ///
    /// The new generation is prepared while the old generation remains active.
    /// A missing required service leaves the reload pending and the old
    /// generation keeps serving; cancelling the reload only removes the
    /// operation. Publication atomically retires the old activation's
    /// registrations and inserts the new staged set, so there is no window in
    /// which both generations are visible. Dependency checks use only the
    /// services visible from `target` and the records owned by that scope.
    ///
    /// Existing handles and leases remain valid; they keep the old value and
    /// old generation. A load or publication failure leaves the old generation
    /// active and returns
    /// [`KernelErrorCode::PluginLoadFailed`](crate::KernelErrorCode::PluginLoadFailed).
    /// A second reload while one is pending fails with
    /// [`KernelErrorCode::ReloadAlreadyPending`](crate::KernelErrorCode::ReloadAlreadyPending).
    /// Dropping the returned future cancels only the operation it started; a
    /// current generation stays active and a never-published replacement does
    /// not publish later.
    pub async fn reload_in(
        &self,
        target: ScopeId,
        factory: Arc<dyn PluginFactory>,
    ) -> Result<ReloadOutcome, KernelError> {
        self.reload_in_with_cancellation(target, factory, None)
            .await
    }

    /// Reloads one plugin in the root scope with an optional cancellation
    /// signal.
    pub async fn reload_with_cancellation(
        &self,
        factory: Arc<dyn PluginFactory>,
        cancellation: Option<&Cancellation>,
    ) -> Result<ReloadOutcome, KernelError> {
        self.reload_in_with_cancellation(self.inner.scope.id(), factory, cancellation)
            .await
    }

    /// Reloads one plugin in `target` and observes the committed replacement
    /// before the previous generation is revoked or drained.
    ///
    /// The new generation is prepared while the old one serves, exactly as for
    /// [`Kernel::reload_in`]. Once publication succeeds, `on_committed` runs
    /// synchronously with the committed [`PluginHandle`] and the replaced
    /// generation, before the replaced activation's effects are revoked and
    /// drained. A host uses this window to stop work that belongs to the
    /// replaced generation so a blocked old callback cannot hold the drain. A
    /// failed or cancelled reload never invokes the callback and leaves the
    /// old generation serving.
    ///
    /// The callback runs outside kernel locks. It must be quick and must not
    /// call back into blocking kernel operations that wait on the old
    /// activation's leases.
    pub async fn reload_in_with_commit_hook<F>(
        &self,
        target: ScopeId,
        factory: Arc<dyn PluginFactory>,
        on_committed: F,
    ) -> Result<ReloadOutcome, KernelError>
    where
        F: FnOnce(PluginHandle, Generation),
    {
        self.reload_in_inner(target, factory, None, on_committed)
            .await
    }

    /// Reloads one plugin in `target` with an optional cancellation signal.
    ///
    /// If `cancellation` is signalled while the replaced generation still
    /// waits for active leases, the call stops waiting and returns
    /// [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
    /// with the active lease count. The new generation stays active; the old
    /// revoked group is recorded in the kernel's pending drains and finished
    /// by [`Kernel::drain_pending`].
    pub async fn reload_in_with_cancellation(
        &self,
        target: ScopeId,
        factory: Arc<dyn PluginFactory>,
        cancellation: Option<&Cancellation>,
    ) -> Result<ReloadOutcome, KernelError> {
        self.reload_in_inner(target, factory, cancellation, |_, _| {})
            .await
    }

    async fn reload_in_inner<F>(
        &self,
        target: ScopeId,
        factory: Arc<dyn PluginFactory>,
        cancellation: Option<&Cancellation>,
        on_committed: F,
    ) -> Result<ReloadOutcome, KernelError>
    where
        F: FnOnce(PluginHandle, Generation),
    {
        let provider = self.provider_scope(target)?;
        self.ensure_scope_hook(&provider)?;
        let plugin_id = factory.descriptor().id();
        let key = (provider.id(), plugin_id);
        let operation = self.begin_operation(&provider, factory, OperationKind::Reload)?;
        let mut caller = CallerOperation::new(self, key.clone(), operation);
        let result = self
            .drive_operation(key.clone(), operation, DriveMode::Wait)
            .await;
        caller.disarm();
        let result = result?;
        let (handle, previous_activation) = match result {
            OperationResult::Replaced { handle, previous } => (handle, previous),
            OperationResult::Activated(_) | OperationResult::Pending => {
                return Err(KernelError::internal_state(
                    "a reload did not report the generation it replaced",
                ));
            }
        };
        let previous_generation = previous_activation.generation;
        on_committed(handle.clone(), previous_generation);
        let previous_drain = self
            .drain_activation(key, previous_activation, cancellation, Vec::new())
            .await?;
        let _settled = self.settle_pending().await;
        Ok(ReloadOutcome {
            handle,
            previous_generation,
            previous_drain,
        })
    }

    /// Drives every operation that became ready.
    ///
    /// The pass first reconciles the active plugins against the current
    /// services: a required provider that disappeared pends or deactivates its
    /// dependents according to their descriptor, and a compatible replacement
    /// restarts them only when they asked for it. It then drives every pending
    /// operation that has no caller, creating the dependent generation with
    /// [`PluginFactory::create`]. Operations that are still missing a required
    /// service stay pending and are reported in the result.
    ///
    /// The kernel has no executor, so a host that registers a service directly
    /// through [`Scope::register`] calls this to let waiting dependents finish.
    /// A caller-driven [`Kernel::mount`] or [`Kernel::reload`] already settles
    /// on its own.
    /// Drives every operation that became ready.
    ///
    /// The pass first reconciles the active plugins against the current
    /// services: a required provider that disappeared pends or deactivates its
    /// dependents according to their descriptor, and a compatible replacement
    /// restarts them only when they asked for it. It then drives every pending
    /// operation that has no caller, creating the dependent generation with
    /// [`PluginFactory::create`]. Operations that are still missing a required
    /// service stay pending and are reported in the result.
    ///
    /// The kernel has no executor, so a host that registers a service directly
    /// through [`Scope::register`] calls this to let waiting dependents finish.
    /// A caller-driven [`Kernel::mount`] or [`Kernel::reload`] already settles
    /// on its own.
    ///
    /// A dependency cascade that has to drain a revoked activation is
    /// cancellable with [`Kernel::settle_pending_with_cancellation`]. This
    /// convenience entry has no token, so its drain wait completes when the
    /// last lease is released.
    pub async fn settle_pending(&self) -> SettlementReport {
        // Without a cancellation token no drain can report cancellation.
        self.settle_pending_inner(None).await.unwrap_or_default()
    }

    /// Drives ready operations until completion or cancellation.
    ///
    /// Cancellation is observed while a dependency cascade drains a revoked
    /// activation. The cancelled group and the operations that already
    /// completed cleaning up stay recorded; the return value is
    /// [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
    /// with the live lease count of the group that stopped. A later
    /// [`Kernel::drain_pending`] or settle call resumes the remaining cleanup.
    /// Every other failure is reported in the returned
    /// [`SettlementReport::failed`] list, exactly as for
    /// [`Kernel::settle_pending`].
    pub async fn settle_pending_with_cancellation(
        &self,
        cancellation: &Cancellation,
    ) -> Result<SettlementReport, KernelError> {
        self.settle_pending_inner(Some(cancellation)).await
    }

    async fn settle_pending_inner(
        &self,
        cancellation: Option<&Cancellation>,
    ) -> Result<SettlementReport, KernelError> {
        self.run_handler_unload_requests().await;
        let mut report = SettlementReport::default();
        for _ in 0..MAX_SETTLE_ROUNDS {
            let revoked = self.reconcile(cancellation).await?;
            let candidates = {
                let plugins = lock(&self.inner.plugins);
                plugins
                    .iter()
                    .filter_map(|(key, record)| {
                        let operation = record.operation.as_ref()?;
                        let drivable = !operation.driving
                            && !operation.waiting
                            && operation.state == PluginState::Pending;
                        drivable.then_some((key.clone(), operation.id))
                    })
                    .collect::<Vec<_>>()
            };
            let mut progressed = revoked;
            for (key, operation) in candidates {
                let mut guard = SettledOperationGuard {
                    inner: Arc::clone(&self.inner),
                    key: key.clone(),
                    operation,
                    armed: true,
                };
                let driven = self
                    .drive_operation(key.clone(), operation, DriveMode::Once)
                    .await;
                guard.disarm();
                match driven {
                    Ok(OperationResult::Activated(handle)) => {
                        report.activated.push(handle);
                        progressed = true;
                    }
                    Ok(OperationResult::Replaced { handle, previous }) => {
                        let _drained = self
                            .drain_activation(key.clone(), previous, cancellation, Vec::new())
                            .await?;
                        report.activated.push(handle);
                        progressed = true;
                    }
                    Ok(OperationResult::Pending) => {}
                    Err(error) if error.code() == crate::KernelErrorCode::OperationCancelled => {}
                    Err(error) => {
                        report.failed.push((key.0, key.1, error));
                        progressed = true;
                    }
                }
            }
            if !progressed {
                break;
            }
        }
        report.pending = self.pending_operations();
        Ok(report)
    }

    /// Finishes every effect group that a cancelled reload, unload,
    /// dependency cascade or provider scope close left revoked.
    ///
    /// Each pending group is drained with no cancellation token, so the future
    /// completes once every outstanding lease is released and every cleanup
    /// has run. Reports are returned in entry order. A record that was left
    /// `UNLOADING` by a cancelled unload transitions to `DISPOSED` and is
    /// removed when its group finishes; a reload or cascade leaves the active
    /// record untouched because it belongs to a different generation. A scope
    /// close already removed its records, so draining only completes cleanup.
    ///
    /// A second call returns an empty vector when nothing is pending. The
    /// kernel does not add a timeout: a lease that is never released keeps the
    /// method waiting, and the host decides how to handle that condition.
    pub async fn drain_pending(&self) -> Vec<DrainReport> {
        // Without a cancellation token no drain can report cancellation.
        self.drain_pending_inner(None).await.unwrap_or_default()
    }

    /// Finishes every pending effect group until completion or cancellation.
    ///
    /// Cancellation is checked while a group waits for leases. A cancelled
    /// call returns
    /// [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
    /// with the live lease count of the group that stopped and restores that
    /// group, plus every group it had not reached yet, to the pending list. No
    /// cleanup callback is lost and a later call resumes from the same position.
    pub async fn drain_pending_with_cancellation(
        &self,
        cancellation: &Cancellation,
    ) -> Result<Vec<DrainReport>, KernelError> {
        self.drain_pending_inner(Some(cancellation)).await
    }

    async fn drain_pending_inner(
        &self,
        cancellation: Option<&Cancellation>,
    ) -> Result<Vec<DrainReport>, KernelError> {
        self.run_handler_unload_requests().await;
        let pending = {
            let mut pending = lock(&self.inner.pending_drains);
            std::mem::take(&mut *pending)
        };

        let mut batch = PendingDrainBatch {
            inner: Arc::clone(&self.inner),
            entries: VecDeque::from(pending),
        };
        let mut reports = Vec::with_capacity(batch.entries.len());
        while let Some(entry) = batch.entries.front() {
            match drain_effects(&entry.effects, cancellation).await {
                DrainOutcome::Completed(mut report) => {
                    let Some(entry) = batch.entries.pop_front() else {
                        return Err(KernelError::internal_state(
                            "a pending drain disappeared while it was draining",
                        ));
                    };
                    for failure in entry.failures {
                        report.push_failure(failure);
                    }
                    self.finish_pending_unload(entry.scope_id, entry.plugin, entry.generation);
                    reports.push(report);
                }
                DrainOutcome::Cancelled { active_leases } => {
                    return Err(KernelError::drain_cancelled(
                        entry.plugin.clone(),
                        entry.effects.owner(),
                        entry.generation,
                        active_leases,
                    ));
                }
            }
        }
        Ok(reports)
    }

    /// Shuts the kernel down and returns one report per activation.
    ///
    /// The sequence is: stop accepting new operations and events, cancel every
    /// pending operation and wake its waiter, revoke every remaining effect
    /// group, close every plugin's private scope, run every stop hook, drain
    /// every group and every pending drain, close the provider scope and mark
    /// the kernel complete.
    ///
    /// The call is repeatable. A second call returns an empty vector only when
    /// shutdown has actually completed. While another caller is still stopping
    /// or draining, a concurrent call waits for that caller instead of
    /// reporting completion. A cancelled shutdown leaves the remaining work in
    /// the kernel; [`Kernel::shutdown`], [`Kernel::shutdown_with_cancellation`]
    /// or [`Kernel::drain_pending`] can finish it later. Cancellation can
    /// interrupt a stop hook, in which case a later shutdown runs that hook
    /// again with the same instance.
    ///
    /// A plugin that failed before it created effects has no drain report and
    /// reports `None`.
    pub async fn shutdown(&self) -> Vec<PluginShutdownReport> {
        // Without a cancellation token no drain or stop can be cancelled.
        self.shutdown_inner(None).await.unwrap_or_default()
    }

    /// Shuts the kernel down until completion or cancellation.
    ///
    /// Cancellation is observed before a stop hook, while a stop hook runs and
    /// while an effect group waits for leases. A cancelled call returns
    /// [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
    /// with the live lease count of the activation that stopped, restores every
    /// not-yet-drained activation and pending drain in the kernel, and lets
    /// [`Kernel::drain_pending`] finish groups that were handed to it. New
    /// mounts and emits keep failing after a cancellation because shutdown has
    /// begun.
    pub async fn shutdown_with_cancellation(
        &self,
        cancellation: &Cancellation,
    ) -> Result<Vec<PluginShutdownReport>, KernelError> {
        self.shutdown_inner(Some(cancellation)).await
    }

    async fn shutdown_inner(
        &self,
        cancellation: Option<&Cancellation>,
    ) -> Result<Vec<PluginShutdownReport>, KernelError> {
        loop {
            let role = {
                let mut state = lock(&self.inner.shutdown);
                match state.phase {
                    ShutdownPhase::Complete => return Ok(Vec::new()),
                    ShutdownPhase::Running => {
                        let id = self
                            .inner
                            .shutdown_next_waiter
                            .fetch_add(1, Ordering::Relaxed);
                        ShutdownRole::Wait(ShutdownWait {
                            inner: Arc::clone(&self.inner),
                            id,
                        })
                    }
                    ShutdownPhase::Idle => {
                        state.phase = ShutdownPhase::Running;
                        // Close the door before releasing the phase lock so a
                        // concurrent mount cannot slip in between "shutdown
                        // began" and the work extraction.
                        self.inner.shutdown_started.store(true, Ordering::Release);
                        self.inner.events.begin_shutdown();
                        ShutdownRole::Drive
                    }
                }
            };

            let work = match role {
                ShutdownRole::Wait(wait) => {
                    wait.await;
                    continue;
                }
                ShutdownRole::Drive => self.prepare_shutdown(),
            };
            let mut driver = ShutdownDriver {
                inner: Arc::clone(&self.inner),
                work: Some(work),
            };

            let outcome = match driver.work_mut() {
                Some(work) => self.run_shutdown_work(work, cancellation).await,
                // The driver owns the work until it either completes or
                // restores it; this branch is unreachable.
                None => Ok(()),
            };

            match outcome {
                Ok(()) => {
                    self.inner.scope.close();
                    let reports = driver.complete();
                    self.inner.shutdown_complete.store(true, Ordering::Release);
                    return Ok(reports);
                }
                Err(error) => {
                    driver.restore();
                    return Err(error);
                }
            }
        }
    }

    /// Takes the kernel's shutdown work, or resumes the work an earlier
    /// cancelled call stored.
    fn prepare_shutdown(&self) -> ShutdownWork {
        if let Some(mut work) = lock(&self.inner.shutdown).work.take() {
            // A cancelled call returns its not-yet-drained groups to the
            // pending list so that `drain_pending` can finish them. A resumed
            // shutdown takes them back before finishing the scope.
            let mut pending = lock(&self.inner.pending_drains);
            work.pending.extend(std::mem::take(&mut *pending));
            return work;
        }

        let (records, pending) = {
            let _commit = lock(&self.inner.commit);
            self.inner.cancel_all_operations();
            let mut plugins = lock(&self.inner.plugins);
            let mut pending = lock(&self.inner.pending_drains);
            (std::mem::take(&mut *plugins), std::mem::take(&mut *pending))
        };

        let pending_keys = pending
            .iter()
            .map(|entry| (entry.scope_id, entry.plugin.clone(), entry.generation))
            .collect::<BTreeSet<_>>();

        let mut activations = Vec::with_capacity(records.len());
        for ((scope_id, plugin), mut record) in records {
            let generation = record.generation;
            let activation = record.current.take();
            let (owner, effects, plugin_instance) = match activation {
                Some(activation) => {
                    activation.token.revoke();
                    activation.effects.revoke();
                    activation.scope.close();
                    (
                        Some(activation.owner),
                        Some(activation.effects),
                        Some(activation.plugin),
                    )
                }
                None => (None, None, None),
            };
            if effects.is_none() && plugin_instance.is_none() {
                continue;
            }
            let covered_by_pending =
                effects.is_none() && pending_keys.contains(&(scope_id, plugin.clone(), generation));
            activations.push(ShutdownActivation {
                scope_id,
                plugin,
                owner,
                generation,
                effects,
                plugin_instance,
                stop_failures: Vec::new(),
                stopped: false,
                covered_by_pending,
            });
        }

        ShutdownWork {
            activations,
            pending: VecDeque::from(pending),
            reports: Vec::new(),
            next_stop: 0,
            next_drain: 0,
        }
    }

    async fn run_shutdown_work(
        &self,
        work: &mut ShutdownWork,
        cancellation: Option<&Cancellation>,
    ) -> Result<(), KernelError> {
        while work.next_stop < work.activations.len() {
            let index = work.next_stop;
            let (stopped, plugin_id, generation, owner) = {
                let activation = &work.activations[index];
                (
                    activation.stopped,
                    activation.plugin.clone(),
                    activation.generation,
                    activation.owner,
                )
            };
            if stopped {
                work.next_stop += 1;
                continue;
            }
            let active_leases = work.activations[index]
                .effects
                .as_ref()
                .map(EffectGroup::pending_lease_count)
                .unwrap_or(0);
            if cancellation
                .map(Cancellation::is_cancelled)
                .unwrap_or(false)
            {
                if let Some(owner) = owner {
                    return Err(KernelError::drain_cancelled(
                        plugin_id,
                        owner,
                        generation,
                        active_leases,
                    ));
                }
                work.next_stop = work.activations.len();
                break;
            }

            if work.activations[index].plugin_instance.is_none() {
                work.activations[index].stopped = true;
                work.next_stop += 1;
                continue;
            }
            let outcome = stop_plugin_in_slot(
                &mut work.activations[index].plugin_instance,
                &plugin_id,
                generation,
                cancellation,
            )
            .await;
            match outcome {
                PluginStop::Completed(result) => {
                    if let Err(error) = result {
                        work.activations[index].stop_failures.push(error);
                    }
                    work.activations[index].stopped = true;
                    work.next_stop += 1;
                }
                PluginStop::Panicked(error) => {
                    work.activations[index].stop_failures.push(error);
                    work.activations[index].stopped = true;
                    work.next_stop += 1;
                }
                PluginStop::Cancelled => {
                    let Some(owner) = owner else {
                        // A record without a current activation has no stop
                        // hook to cancel; leave it for the drain phase.
                        work.activations[index].stopped = true;
                        work.next_stop += 1;
                        continue;
                    };
                    return Err(KernelError::drain_cancelled(
                        plugin_id,
                        owner,
                        generation,
                        active_leases,
                    ));
                }
            }
        }

        while work.next_drain < work.activations.len() {
            let index = work.next_drain;
            if work.activations[index].covered_by_pending {
                work.next_drain += 1;
                continue;
            }
            let (scope_id, plugin, owner, generation) = {
                let activation = &work.activations[index];
                (
                    activation.scope_id,
                    activation.plugin.clone(),
                    activation.owner,
                    activation.generation,
                )
            };
            let effects = work.activations[index].effects.take();
            let stop_failures = std::mem::take(&mut work.activations[index].stop_failures);
            let Some(effects) = effects else {
                let report = stop_only_report(plugin.clone(), owner, generation, stop_failures);
                work.reports.push(PluginShutdownReport {
                    scope_id,
                    plugin,
                    generation,
                    report,
                });
                work.next_drain += 1;
                continue;
            };
            let owner = owner.unwrap_or_else(|| effects.owner());
            match drain_effects(&effects, cancellation).await {
                DrainOutcome::Completed(mut report) => {
                    for failure in stop_failures {
                        report.push_failure(failure);
                    }
                    work.reports.push(PluginShutdownReport {
                        scope_id,
                        plugin,
                        generation,
                        report: Some(report),
                    });
                    work.next_drain += 1;
                }
                DrainOutcome::Cancelled { active_leases } => {
                    // Hand the resumable group to the pending list so that
                    // `drain_pending` can finish it even if the host never
                    // calls shutdown again.
                    work.activations[index].effects = None;
                    work.activations[index].stop_failures = Vec::new();
                    work.activations[index].covered_by_pending = true;
                    work.pending.push_front(PendingDrain {
                        scope_id,
                        plugin: plugin.clone(),
                        generation,
                        effects,
                        failures: stop_failures,
                        origin: PendingDrainOrigin::Cancelled,
                    });
                    return Err(KernelError::drain_cancelled(
                        plugin,
                        owner,
                        generation,
                        active_leases,
                    ));
                }
            }
        }

        while let Some(entry) = work.pending.pop_front() {
            match drain_effects(&entry.effects, cancellation).await {
                DrainOutcome::Completed(mut report) => {
                    for failure in entry.failures {
                        report.push_failure(failure);
                    }
                    work.reports.push(PluginShutdownReport {
                        scope_id: entry.scope_id,
                        plugin: entry.plugin,
                        generation: entry.generation,
                        report: Some(report),
                    });
                }
                DrainOutcome::Cancelled { active_leases } => {
                    let error = KernelError::drain_cancelled(
                        entry.plugin.clone(),
                        entry.effects.owner(),
                        entry.generation,
                        active_leases,
                    );
                    work.pending.push_front(entry);
                    return Err(error);
                }
            }
        }

        Ok(())
    }

    /// Applies every owner-unload request queued by an event handler.
    ///
    /// Requests are executed after the dispatch that queued them returns, so
    /// the handler lease is already released and the unload drain cannot wait
    /// for the handler itself.
    async fn run_handler_unload_requests(&self) {
        let requests = self.inner.events.take_unload_requests();
        if self.inner.shutdown_started.load(Ordering::Acquire) {
            return;
        }
        for request in requests {
            if let Some((scope, plugin)) = self.unload_request_target(&request) {
                // A requested unload settles again, so the call is boxed to
                // keep the future type finite. The request set was taken
                // before the call, so the nested settle sees no request and
                // cannot recurse into another unload.
                let _outcome =
                    Box::pin(self.unload_in_with_cancellation(scope, plugin, None)).await;
            }
        }
    }

    fn unload_request_target(&self, request: &HandlerUnloadRequest) -> Option<(ScopeId, PluginId)> {
        let plugins = lock(&self.inner.plugins);
        plugins.iter().find_map(|((scope, plugin), record)| {
            let matches = record.current.as_ref().is_some_and(|current| {
                current.owner == request.owner()
                    && current.generation == request.generation()
                    && plugin == &request.plugin()
            });
            matches.then_some((*scope, plugin.clone()))
        })
    }

    /// Resolves a target provider scope in this kernel's scope tree.
    ///
    /// A closed scope or a scope owned by another kernel tree is not present
    /// in this root's index, so both are reported as
    /// [`KernelErrorCode::ScopeNotFound`](crate::KernelErrorCode::ScopeNotFound).
    fn provider_scope(&self, target: ScopeId) -> Result<Scope, KernelError> {
        self.inner.scope.find_scope(target)
    }

    /// Installs the close hook that cleans `provider`'s plugin records once.
    ///
    /// The root scope installs its hook in [`Kernel::new`]; every other
    /// target installs one the first time a plugin is mounted there. The hook
    /// owns only a `Weak` kernel reference so it cannot keep the kernel alive.
    fn ensure_scope_hook(&self, provider: &Scope) -> Result<(), KernelError> {
        if provider.is_closed() {
            return Err(KernelError::scope_not_found(provider.id()));
        }
        if provider.id() == self.inner.scope.id() {
            return Ok(());
        }
        let installed = lock(&self.inner.hooked_scopes).insert(provider.id());
        if installed {
            let weak = Arc::downgrade(&self.inner);
            provider.add_close_hook(move |closed| {
                if let Some(inner) = weak.upgrade() {
                    inner.cleanup_scope(closed, false);
                }
            });
        }
        if self.inner.scope.find_scope(provider.id()).is_err() {
            return Err(KernelError::scope_not_found(provider.id()));
        }
        Ok(())
    }

    /// Validates a descriptor and registers the operation record in `provider`.
    fn begin_operation(
        &self,
        provider: &Scope,
        factory: Arc<dyn PluginFactory>,
        kind: OperationKind,
    ) -> Result<OperationId, KernelError> {
        let descriptor = factory.descriptor().clone();
        let plugin_id = descriptor.id();
        let key = (provider.id(), plugin_id.clone());
        let operation = OperationId::allocate();
        let generation = Generation::allocate();

        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);

        if self.inner.shutdown_started.load(Ordering::Acquire) {
            return Err(KernelError::scope_closed(self.inner.scope.id()));
        }
        if provider.is_closed() {
            return Err(KernelError::scope_not_found(provider.id()));
        }

        let known = known_descriptors(&plugins, provider);
        if let Err(error) = validate_strong_graph(provider.id(), &descriptor, &known) {
            if kind == OperationKind::Mount && !plugins.contains_key(&key) {
                plugins.insert(
                    key,
                    PluginRecord {
                        provider: provider.clone(),
                        factory,
                        descriptor,
                        generation,
                        current: None,
                        operation: None,
                        state: PluginState::Failed,
                    },
                );
            }
            return Err(error);
        }

        match plugins.get_mut(&key) {
            Some(record) => {
                if kind == OperationKind::Mount {
                    return Err(KernelError::duplicate_plugin(plugin_id));
                }
                if record.current.is_none() {
                    return Err(KernelError::invalid_state_transition(
                        plugin_id,
                        record.record_state(),
                        PluginState::Active,
                    ));
                }
                if let Some(pending) = record.operation.as_ref() {
                    return Err(KernelError::reload_already_pending(plugin_id, pending.id));
                }
                record.operation = Some(OperationSlot::new(
                    operation,
                    kind,
                    generation,
                    factory,
                    descriptor,
                    record.current.as_ref().map(|current| current.owner),
                ));
                Ok(operation)
            }
            None => {
                if kind != OperationKind::Mount {
                    return Err(KernelError::invalid_state_transition(
                        plugin_id,
                        PluginState::Disposed,
                        PluginState::Loading,
                    ));
                }
                plugins.insert(
                    key,
                    PluginRecord {
                        provider: provider.clone(),
                        factory: Arc::clone(&factory),
                        descriptor: descriptor.clone(),
                        generation,
                        current: None,
                        operation: Some(OperationSlot::new(
                            operation, kind, generation, factory, descriptor, None,
                        )),
                        state: PluginState::Pending,
                    },
                );
                Ok(operation)
            }
        }
    }

    /// Drives one operation to activation, to a terminal failure or, in
    /// [`DriveMode::Once`], back to pending without waiting.
    async fn drive_operation(
        &self,
        key: PluginKey,
        operation: OperationId,
        mode: DriveMode,
    ) -> Result<OperationResult, KernelError> {
        loop {
            let (descriptor, excluded, strict_scope, factory, provider) = {
                let _commit = lock(&self.inner.commit);
                let mut plugins = lock(&self.inner.plugins);
                let record = match plugins.get_mut(&key) {
                    Some(record) => record,
                    None => return Err(KernelError::operation_cancelled(key.1.clone(), operation)),
                };
                let slot = match record.operation.as_mut() {
                    Some(slot) if slot.id == operation => slot,
                    _ => return Err(KernelError::operation_cancelled(key.1.clone(), operation)),
                };
                if slot.cancelled {
                    return Err(KernelError::operation_cancelled(key.1.clone(), operation));
                }
                if slot.driving || slot.waiting {
                    return Err(KernelError::reload_already_pending(
                        key.1.clone(),
                        operation,
                    ));
                }
                slot.driving = true;
                let strict_scope = slot.initial_check;
                slot.initial_check = false;
                (
                    slot.descriptor.clone(),
                    slot.excluded_owner,
                    strict_scope,
                    Arc::clone(&slot.factory),
                    record.provider.clone(),
                )
            };

            let watch = self.inner.scope.index().watch(required_names(&descriptor));
            let missing =
                match self.dependency_status(&provider, &descriptor, excluded, !strict_scope) {
                    Ok(missing) => missing,
                    Err(error) => {
                        self.fail_operation(key.clone(), operation, &error);
                        return Err(error);
                    }
                };

            if !missing.is_empty() {
                if mode == DriveMode::Once {
                    self.release_operation(key, operation, missing);
                    return Ok(OperationResult::Pending);
                }
                {
                    let _commit = lock(&self.inner.commit);
                    let mut plugins = lock(&self.inner.plugins);
                    let record = match plugins.get_mut(&key) {
                        Some(record) => record,
                        None => {
                            return Err(KernelError::operation_cancelled(key.1.clone(), operation))
                        }
                    };
                    let slot = match record.operation.as_mut() {
                        Some(slot) if slot.id == operation => slot,
                        _ => {
                            return Err(KernelError::operation_cancelled(key.1.clone(), operation))
                        }
                    };
                    if slot.cancelled {
                        return Err(KernelError::operation_cancelled(key.1.clone(), operation));
                    }
                    slot.driving = false;
                    slot.waiting = true;
                    slot.missing = missing;
                    slot.watch = Some(watch.shared());
                }
                watch.await;
                {
                    let _commit = lock(&self.inner.commit);
                    let mut plugins = lock(&self.inner.plugins);
                    if let Some(record) = plugins.get_mut(&key) {
                        if let Some(slot) = record.operation.as_mut() {
                            if slot.id == operation {
                                slot.waiting = false;
                                slot.watch = None;
                            }
                        }
                    }
                }
                continue;
            }

            drop(watch);

            let generation = Generation::allocate();
            {
                let _commit = lock(&self.inner.commit);
                let mut plugins = lock(&self.inner.plugins);
                let record = match plugins.get_mut(&key) {
                    Some(record) => record,
                    None => return Err(KernelError::operation_cancelled(key.1.clone(), operation)),
                };
                let slot = match record.operation.as_mut() {
                    Some(slot) if slot.id == operation => slot,
                    _ => return Err(KernelError::operation_cancelled(key.1.clone(), operation)),
                };
                if slot.cancelled {
                    return Err(KernelError::operation_cancelled(key.1.clone(), operation));
                }
                slot.generation = generation;
                slot.state = PluginState::Loading;
                slot.missing.clear();
            }

            let instance = match catch_sync(|| factory.create()) {
                Ok(Ok(instance)) => instance,
                Ok(Err(error)) => {
                    self.fail_operation(key.clone(), operation, &error);
                    return Err(error);
                }
                Err(_payload) => {
                    let error =
                        KernelError::plugin_panicked(key.1.clone(), generation, PanicStage::Create);
                    self.fail_operation(key.clone(), operation, &error);
                    return Err(error);
                }
            };

            let activation = match lifecycle::activate(
                instance,
                &descriptor,
                &provider,
                &self.inner.events,
                generation,
            )
            .await
            {
                Ok(activation) => activation,
                Err(error) => {
                    self.fail_operation(key.clone(), operation, &error);
                    return Err(error);
                }
            };

            match self.commit_operation(key.clone(), operation, generation, activation) {
                Ok(result) => return Ok(result),
                Err(CommitFailure::Retry(activation)) => {
                    self.rollback_activation(*activation).await;
                    continue;
                }
                Err(CommitFailure::Failed(error, activation)) => {
                    let error = wrap_publication_error(key.1.clone(), generation, error);
                    let rolled_back = self.rollback_failure(*activation, error).await;
                    self.fail_operation(key, operation, &rolled_back);
                    return Err(rolled_back);
                }
            }
        }
    }

    /// Publishes one prepared activation if the operation is still current.
    fn commit_operation(
        &self,
        key: PluginKey,
        operation: OperationId,
        generation: Generation,
        activation: Activation,
    ) -> Result<OperationResult, CommitFailure> {
        let provider = match self.inner.scope.find_scope(key.0) {
            Ok(provider) => provider,
            Err(_) => {
                return Err(CommitFailure::Failed(
                    KernelError::operation_cancelled(key.1, operation),
                    Box::new(activation),
                ));
            }
        };
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);

        if self.inner.shutdown_started.load(Ordering::Acquire) {
            return Err(CommitFailure::Failed(
                KernelError::operation_cancelled(key.1, operation),
                Box::new(activation),
            ));
        }

        let (descriptor, excluded, version, factory) = {
            let record = match plugins.get_mut(&key) {
                Some(record) => record,
                None => {
                    return Err(CommitFailure::Failed(
                        KernelError::operation_cancelled(key.1, operation),
                        Box::new(activation),
                    ));
                }
            };
            let slot = match record.operation.as_mut() {
                Some(slot) if slot.id == operation && slot.generation == generation => slot,
                _ => {
                    return Err(CommitFailure::Failed(
                        KernelError::operation_cancelled(key.1, operation),
                        Box::new(activation),
                    ));
                }
            };
            if slot.cancelled {
                return Err(CommitFailure::Failed(
                    KernelError::operation_cancelled(key.1, operation),
                    Box::new(activation),
                ));
            }
            slot.driving = false;
            let version = slot.descriptor.version();
            (
                slot.descriptor.clone(),
                slot.excluded_owner,
                version,
                Arc::clone(&slot.factory),
            )
        };

        let missing =
            match self.dependency_status_locked(&plugins, &provider, &descriptor, excluded, true) {
                Ok(missing) => missing,
                Err(error) => return Err(CommitFailure::Failed(error, Box::new(activation))),
            };
        if !missing.is_empty() {
            if let Some(record) = plugins.get_mut(&key) {
                if let Some(slot) = record.operation.as_mut() {
                    if slot.id == operation && slot.generation == generation {
                        slot.state = PluginState::Pending;
                        slot.missing = missing;
                    }
                }
            }
            return Err(CommitFailure::Retry(Box::new(activation)));
        }

        let known = known_descriptors(&plugins, &provider);
        if let Err(error) = validate_strong_graph(provider.id(), &descriptor, &known) {
            return Err(CommitFailure::Failed(error, Box::new(activation)));
        }

        let retire = match excluded {
            Some(owner) => vec![owner],
            None => Vec::new(),
        };

        if let Err(error) = activation.scope.publish_staged(&activation.private, &[]) {
            return Err(CommitFailure::Failed(error, Box::new(activation)));
        }
        if let Err(error) = provider.publish_staged(&activation.provides, &retire) {
            activation.scope.retract_published(&activation.private);
            return Err(CommitFailure::Failed(error, Box::new(activation)));
        }
        for subscription in &activation.events {
            subscription.publish();
        }
        activation.token.publish();

        let providers = self.provider_generations(&provider, &descriptor);
        let Activation {
            plugin: instance,
            owner,
            generation: published_generation,
            effects,
            scope,
            provides,
            private,
            events,
            token,
        } = activation;

        let previous = {
            let record = match plugins.get_mut(&key) {
                Some(record) => record,
                None => {
                    provider.retract_published(&provides);
                    return Err(CommitFailure::Failed(
                        KernelError::operation_cancelled(key.1, operation),
                        Box::new(Activation {
                            plugin: instance,
                            owner,
                            generation: published_generation,
                            effects,
                            scope,
                            provides,
                            private,
                            events,
                            token,
                        }),
                    ));
                }
            };
            let previous = record.current.replace(CurrentActivation {
                plugin: instance,
                owner,
                generation: published_generation,
                scope,
                effects,
                token,
                events,
                providers,
            });
            record.factory = factory;
            record.descriptor = descriptor;
            record.generation = published_generation;
            record.state = PluginState::Active;
            record.operation = None;
            previous
        };

        let handle = PluginHandle {
            scope_id: key.0,
            plugin: key.1,
            version,
            generation: published_generation,
            state: PluginState::Active,
        };
        match previous {
            Some(previous) => {
                previous.token.revoke();
                Ok(OperationResult::Replaced { handle, previous })
            }
            None => Ok(OperationResult::Activated(handle)),
        }
    }

    fn provider_generations(
        &self,
        provider: &Scope,
        descriptor: &PluginDescriptor,
    ) -> BTreeMap<ServiceDeclaration, Generation> {
        let mut providers = BTreeMap::new();
        for declaration in descriptor.requires() {
            if let Ok(entry) = provider.resolve_declaration(
                declaration.name(),
                declaration.type_id(),
                declaration.type_name(),
                None,
            ) {
                let _previous = providers.insert(declaration.clone(), entry.generation);
            }
        }
        providers
    }

    fn dependency_status(
        &self,
        provider: &Scope,
        descriptor: &PluginDescriptor,
        excluded_owner: Option<OwnerId>,
        outside_scope_is_missing: bool,
    ) -> Result<Vec<PendingDependency>, KernelError> {
        let plugins = lock(&self.inner.plugins);
        self.dependency_status_locked(
            &plugins,
            provider,
            descriptor,
            excluded_owner,
            outside_scope_is_missing,
        )
    }

    /// Returns the required declarations that are not available from
    /// `provider`.
    ///
    /// This is a pure read of the target provider scope and the records
    /// visible to it; it does not record which declarations were ever
    /// satisfiable.
    fn missing_required(
        &self,
        plugins: &BTreeMap<PluginKey, PluginRecord>,
        provider: &Scope,
        descriptor: &PluginDescriptor,
        excluded_owner: Option<OwnerId>,
        outside_scope_is_missing: bool,
    ) -> Result<Vec<PendingDependency>, KernelError> {
        let mut missing = Vec::new();
        for declaration in unique_requires(descriptor) {
            match provider.resolve_declaration(
                declaration.name(),
                declaration.type_id(),
                declaration.type_name(),
                excluded_owner,
            ) {
                Ok(_) => {}
                Err(error) => match error.code() {
                    crate::KernelErrorCode::ServiceNotFound => {
                        missing.push(PendingDependency::new(
                            declaration.clone(),
                            self.inner.pending_reason(plugins, provider, &declaration),
                        ))
                    }
                    crate::KernelErrorCode::ServiceOutsideScope if outside_scope_is_missing => {
                        missing.push(PendingDependency::new(
                            declaration.clone(),
                            self.inner.pending_reason(plugins, provider, &declaration),
                        ))
                    }
                    _ => return Err(error),
                },
            }
        }
        Ok(missing)
    }

    fn dependency_status_locked(
        &self,
        plugins: &BTreeMap<PluginKey, PluginRecord>,
        provider: &Scope,
        descriptor: &PluginDescriptor,
        excluded_owner: Option<OwnerId>,
        outside_scope_is_missing: bool,
    ) -> Result<Vec<PendingDependency>, KernelError> {
        let missing = self.missing_required(
            plugins,
            provider,
            descriptor,
            excluded_owner,
            outside_scope_is_missing,
        )?;
        let missing_services = missing
            .iter()
            .map(PendingDependency::service)
            .collect::<BTreeSet<_>>();
        let mut resolved = lock(&self.inner.resolved_declarations);
        let resolved_in_scope = resolved.entry(provider.id()).or_default();
        for declaration in unique_requires(descriptor) {
            if !missing_services.contains(&declaration) {
                let _inserted = resolved_in_scope.insert(declaration);
            }
        }
        Ok(missing)
    }

    fn release_operation(
        &self,
        key: PluginKey,
        operation: OperationId,
        missing: Vec<PendingDependency>,
    ) {
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);
        if let Some(record) = plugins.get_mut(&key) {
            if let Some(slot) = record.operation.as_mut() {
                if slot.id == operation {
                    slot.driving = false;
                    slot.state = PluginState::Pending;
                    slot.missing = missing;
                }
            }
        }
    }

    fn fail_operation(&self, key: PluginKey, operation: OperationId, error: &KernelError) {
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);
        let record = match plugins.get_mut(&key) {
            Some(record) => record,
            None => return,
        };
        let matches = record
            .operation
            .as_ref()
            .map(|slot| slot.id == operation)
            .unwrap_or(false);
        if !matches {
            return;
        }
        record.operation = None;
        if record.current.is_some() {
            record.state = PluginState::Active;
            return;
        }
        if error.code() == crate::KernelErrorCode::OperationCancelled {
            let _removed = plugins.remove(&key);
            return;
        }
        record.state = PluginState::Failed;
    }

    /// Revokes and drains an activation whose operation stopped before it
    /// published. It never reported a plugin failure: the operation returns to
    /// pending and the next attempt creates a new instance.
    async fn rollback_activation(&self, activation: Activation) {
        let Activation {
            effects,
            scope,
            token,
            mut plugin,
            ..
        } = activation;
        token.revoke();
        effects.revoke();
        scope.close();
        let plugin_id = effects.plugin();
        let generation = effects.generation();
        let _stopped = stop_plugin(&mut plugin, &plugin_id, generation, None).await;
        let _report = effects.drain().await;
    }

    async fn rollback_failure(&self, activation: Activation, source: KernelError) -> KernelError {
        let Activation {
            effects,
            scope,
            token,
            mut plugin,
            ..
        } = activation;
        token.revoke();
        effects.revoke();
        scope.close();
        let plugin_id = effects.plugin();
        let generation = effects.generation();
        let _stopped = stop_plugin(&mut plugin, &plugin_id, generation, None).await;
        lifecycle::rollback(&effects, source).await
    }

    /// Reconciles active plugins against the services visible from their own
    /// target provider scope.
    ///
    /// Returns whether an activation was revoked, which counts as progress for
    /// a settle pass. A service or declaration change in another isolated
    /// scope is not visible here and therefore neither satisfies nor restarts
    /// this record. A cancelled cascade drain is returned to the caller after
    /// the revoked group was recorded in the pending drains.
    async fn reconcile(&self, cancellation: Option<&Cancellation>) -> Result<bool, KernelError> {
        let actions = {
            let _commit = lock(&self.inner.commit);
            let mut plugins = lock(&self.inner.plugins);
            let mut actions = Vec::new();
            let keys = plugins.keys().cloned().collect::<Vec<_>>();
            for key in keys {
                let provider = match self.inner.scope.find_scope(key.0) {
                    Ok(provider) => provider,
                    Err(_) => continue,
                };
                let record = match plugins.get_mut(&key) {
                    Some(record) => record,
                    None => continue,
                };
                let current = match record.current.as_ref() {
                    Some(current) => current,
                    None => continue,
                };
                let descriptor = record.descriptor.clone();
                let mut unavailable = false;
                let mut replaced = false;
                for declaration in unique_requires(&descriptor) {
                    match provider.resolve_declaration(
                        declaration.name(),
                        declaration.type_id(),
                        declaration.type_name(),
                        None,
                    ) {
                        Ok(entry) => {
                            if current.providers.get(&declaration).copied()
                                != Some(entry.generation)
                            {
                                replaced = true;
                            }
                        }
                        Err(_) => {
                            unavailable = true;
                        }
                    }
                }
                if unavailable {
                    actions.push(CascadeAction::Revoke {
                        key,
                        deactivate: descriptor.provider_unavailable_policy()
                            == ProviderUnavailablePolicy::Deactivate,
                    });
                } else if replaced
                    && descriptor.provider_replace_policy() == ProviderReplacePolicy::Restart
                {
                    actions.push(CascadeAction::Restart { key });
                }
            }

            let mut applied = Vec::new();
            for action in actions {
                let record = match plugins.get_mut(&action.key()) {
                    Some(record) => record,
                    None => continue,
                };
                match action {
                    CascadeAction::Restart { key } => {
                        if record.operation.is_none() {
                            let descriptor = record.descriptor.clone();
                            let factory = Arc::clone(&record.factory);
                            record.operation = Some(OperationSlot::new(
                                OperationId::allocate(),
                                OperationKind::Restart,
                                Generation::allocate(),
                                factory,
                                descriptor,
                                record.current.as_ref().map(|current| current.owner),
                            ));
                            applied.push(CascadeAction::Restart { key });
                        }
                    }
                    CascadeAction::Drain { .. } => {}
                    CascadeAction::Revoke { key, deactivate } => {
                        let activation = match record.current.take() {
                            Some(activation) => activation,
                            None => continue,
                        };
                        let descriptor = record.descriptor.clone();
                        if deactivate {
                            record.operation = None;
                            record.state = PluginState::Failed;
                        } else {
                            let factory = Arc::clone(&record.factory);
                            record.operation = Some(OperationSlot::new(
                                OperationId::allocate(),
                                OperationKind::Restart,
                                Generation::allocate(),
                                factory,
                                descriptor,
                                None,
                            ));
                            record.state = PluginState::Pending;
                        }
                        applied.push(CascadeAction::Drain { key, activation });
                    }
                }
            }
            applied
        };

        let mut progressed = false;
        for action in actions {
            if let CascadeAction::Drain { key, activation } = action {
                progressed = true;
                let _drained = self
                    .drain_activation(key, activation, cancellation, Vec::new())
                    .await?;
            }
        }
        Ok(progressed)
    }

    /// Revokes, stops and drains one activation, returning its drain report.
    async fn drain_activation(
        &self,
        key: PluginKey,
        activation: CurrentActivation,
        cancellation: Option<&Cancellation>,
        mut failures: Vec<KernelError>,
    ) -> Result<DrainReport, KernelError> {
        let CurrentActivation {
            plugin: mut instance,
            owner,
            generation,
            scope,
            effects,
            token,
            events,
            ..
        } = activation;

        token.revoke();
        for subscription in &events {
            subscription.close();
        }
        effects.revoke();
        scope.close();

        // The guard owns a handle to the revoked group before the stop hook
        // runs, so dropping the caller future during stop still leaves the
        // group recoverable through `drain_pending`.
        let mut guard = DrainActivationGuard {
            inner: Arc::clone(&self.inner),
            scope_id: key.0,
            plugin: key.1.clone(),
            generation,
            effects: effects.clone(),
            failures: failures.clone(),
            armed: true,
        };

        let plugin_id = effects.plugin();
        match stop_plugin(&mut instance, &plugin_id, generation, None).await {
            PluginStop::Completed(Ok(())) => {}
            PluginStop::Completed(Err(error)) | PluginStop::Panicked(error) => {
                guard.failures.push(error.clone());
                failures.push(error);
            }
            // The unload and cascade drains observe cancellation at the drain
            // wait, not at the stop hook, so this outcome is unreachable here.
            PluginStop::Cancelled => {}
        }
        match drain_effects(&effects, cancellation).await {
            DrainOutcome::Completed(mut report) => {
                guard.disarm();
                for failure in failures {
                    report.push_failure(failure);
                }
                Ok(report)
            }
            DrainOutcome::Cancelled { active_leases } => {
                guard.disarm();
                self.record_pending_drain(PendingDrain {
                    scope_id: key.0,
                    plugin: key.1.clone(),
                    generation,
                    effects,
                    failures,
                    origin: PendingDrainOrigin::Cancelled,
                });
                Err(KernelError::drain_cancelled(
                    key.1,
                    owner,
                    generation,
                    active_leases,
                ))
            }
        }
    }

    fn finish_unload(&self, key: PluginKey) {
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);
        let removable = plugins
            .get(&key)
            .map(|record| record.state == PluginState::Unloading)
            .unwrap_or(false);
        if removable {
            if let Some(record) = plugins.get_mut(&key) {
                let _disposed = record
                    .state
                    .transition_to(PluginState::Disposed, key.1.clone());
            }
            let _removed = plugins.remove(&key);
        }
    }

    fn finish_pending_unload(&self, scope_id: ScopeId, plugin: PluginId, generation: Generation) {
        let key = (scope_id, plugin.clone());
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);
        let removable = plugins
            .get(&key)
            .map(|record| record.state == PluginState::Unloading && record.generation == generation)
            .unwrap_or(false);
        if removable {
            if let Some(record) = plugins.get_mut(&key) {
                let _disposed = record.state.transition_to(PluginState::Disposed, plugin);
            }
            let _removed = plugins.remove(&key);
        }
    }

    fn record_pending_drain(&self, pending: PendingDrain) {
        lock(&self.inner.pending_drains).push(pending);
    }
}

/// How one operation is driven.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DriveMode {
    /// Wait for dependencies, then load. Used by a caller-driven future.
    Wait,
    /// Attempt one load if the dependencies are satisfied, otherwise leave the
    /// operation pending without waiting. Used by a settle pass.
    Once,
}

enum OperationResult {
    Activated(PluginHandle),
    Replaced {
        handle: PluginHandle,
        previous: CurrentActivation,
    },
    Pending,
}

/// The failure of one publication attempt.
///
/// The prepared activation is boxed because it is carried back to the caller
/// for rollback; keeping it inline would make every `Result` on this path pay
/// for the state of a whole activation.
enum CommitFailure {
    /// A required dependency disappeared before publication. The activation is
    /// rolled back and the operation returns to pending.
    Retry(Box<Activation>),
    /// The operation cannot continue. The activation is rolled back and the
    /// record fails.
    Failed(KernelError, Box<Activation>),
}

impl fmt::Debug for OperationResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Activated(handle) => formatter.debug_tuple("Activated").field(handle).finish(),
            Self::Replaced { previous, .. } => formatter
                .debug_struct("Replaced")
                .field("generation", &previous.generation)
                .finish(),
            Self::Pending => formatter.write_str("Pending"),
        }
    }
}

enum CascadeAction {
    Restart {
        key: PluginKey,
    },
    Revoke {
        key: PluginKey,
        deactivate: bool,
    },
    Drain {
        key: PluginKey,
        activation: CurrentActivation,
    },
}

impl CascadeAction {
    fn key(&self) -> PluginKey {
        match self {
            Self::Restart { key } | Self::Revoke { key, .. } | Self::Drain { key, .. } => {
                key.clone()
            }
        }
    }
}

impl Default for Kernel {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for Kernel {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl fmt::Debug for Kernel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Kernel")
            .field("scope", &self.inner.scope)
            .field("plugins", &lock(&self.inner.plugins).len())
            .field("pending_drains", &self.pending_drain_count())
            .field(
                "shutdown_complete",
                &self.inner.shutdown_complete.load(Ordering::Acquire),
            )
            .finish()
    }
}

/// The result of one [`Kernel::settle_pending`] pass.
#[derive(Debug, Default)]
pub struct SettlementReport {
    activated: Vec<PluginHandle>,
    failed: Vec<(ScopeId, PluginId, KernelError)>,
    pending: Vec<PendingOperation>,
}

impl SettlementReport {
    /// Returns the handles activated by this pass, in completion order.
    pub fn activated(&self) -> &[PluginHandle] {
        &self.activated
    }

    /// Returns the operations that failed, with their target scope and the
    /// failure that stopped them.
    pub fn failed(&self) -> &[(ScopeId, PluginId, KernelError)] {
        &self.failed
    }

    /// Returns the operations that are still pending after the pass.
    pub fn pending(&self) -> &[PendingOperation] {
        &self.pending
    }
}

/// A read-only diagnostics handle that remains usable after the kernel is
/// dropped.
///
/// It reports whether the last kernel handle was dropped without a completed
/// [`Kernel::shutdown`] and keeps the `DRAIN_SKIPPED` diagnostics recorded by
/// that fallback.
#[derive(Clone)]
pub struct KernelDiagnostics {
    inner: Arc<KernelDiagnosticsInner>,
}

impl KernelDiagnostics {
    /// Returns whether a kernel was dropped without a completed shutdown.
    pub fn dropped_without_shutdown(&self) -> bool {
        self.inner.dropped_without_shutdown.load(Ordering::Acquire)
    }

    /// Returns the skipped-drain diagnostics recorded at drop time.
    ///
    /// There is one entry per effect group that `Drop` revoked but could not
    /// drain. An empty vector means no drop-time fallback has run or there
    /// was nothing to revoke.
    pub fn skipped_drains(&self) -> Vec<KernelError> {
        lock(&self.inner.skipped_drains).clone()
    }
}

impl fmt::Debug for KernelDiagnostics {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KernelDiagnostics")
            .field("dropped_without_shutdown", &self.dropped_without_shutdown())
            .field("skipped_drains", &lock(&self.inner.skipped_drains).len())
            .finish()
    }
}

/// A value snapshot of one plugin activation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginHandle {
    scope_id: ScopeId,
    plugin: PluginId,
    version: PluginVersion,
    generation: Generation,
    state: PluginState,
}

impl PluginHandle {
    /// Returns the provider scope the activation targets.
    ///
    /// The same plugin name may be active in several isolated scopes, so this
    /// identity is required together with [`PluginHandle::plugin`].
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the plugin identity.
    pub fn plugin(&self) -> PluginId {
        self.plugin.clone()
    }

    /// Returns the plugin version from the current descriptor.
    pub fn version(&self) -> PluginVersion {
        self.version.clone()
    }

    /// Returns the current generation.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the current state.
    pub const fn state(&self) -> PluginState {
        self.state
    }
}

/// The result of a successful unload.
///
/// `report` is `Some` when the record owned an effect group. A plugin that
/// failed before creating effects, or a cancelled pending operation, has
/// nothing to drain and returns `None`.
pub struct UnloadOutcome {
    scope_id: ScopeId,
    plugin: PluginId,
    generation: Generation,
    report: Option<DrainReport>,
}

impl UnloadOutcome {
    /// Returns the provider scope the unloaded plugin targeted.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the unloaded plugin identity.
    pub fn plugin(&self) -> PluginId {
        self.plugin.clone()
    }

    /// Returns the generation that was unloaded.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the drain report when the activation owned effects.
    pub const fn report(&self) -> Option<&DrainReport> {
        self.report.as_ref()
    }
}

impl fmt::Debug for UnloadOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UnloadOutcome")
            .field("scope", &self.scope_id)
            .field("plugin", &self.plugin)
            .field("generation", &self.generation)
            .field("report", &self.report)
            .finish()
    }
}

/// The result of a successful reload.
pub struct ReloadOutcome {
    handle: PluginHandle,
    previous_generation: Generation,
    previous_drain: DrainReport,
}

impl ReloadOutcome {
    /// Returns the new active plugin handle.
    pub fn handle(&self) -> PluginHandle {
        self.handle.clone()
    }

    /// Returns the generation that was replaced.
    pub const fn previous_generation(&self) -> Generation {
        self.previous_generation
    }

    /// Returns the drain report for the replaced generation.
    pub const fn previous_drain(&self) -> &DrainReport {
        &self.previous_drain
    }
}

impl fmt::Debug for ReloadOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReloadOutcome")
            .field("handle", &self.handle)
            .field("previous_generation", &self.previous_generation)
            .field("previous_drain", &self.previous_drain)
            .finish()
    }
}

/// The result of shutting down one plugin activation.
///
/// `report` is `Some` when the activation owned an effect group. A plugin that
/// never created effects reports `None`.
pub struct PluginShutdownReport {
    scope_id: ScopeId,
    plugin: PluginId,
    generation: Generation,
    report: Option<DrainReport>,
}

impl PluginShutdownReport {
    /// Returns the provider scope the shutdown activation targeted.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the plugin identity.
    pub fn plugin(&self) -> PluginId {
        self.plugin.clone()
    }

    /// Returns the generation that was drained.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the drain report, if the activation owned effects.
    pub const fn report(&self) -> Option<&DrainReport> {
        self.report.as_ref()
    }
}

impl fmt::Debug for PluginShutdownReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PluginShutdownReport")
            .field("scope", &self.scope_id)
            .field("plugin", &self.plugin)
            .field("generation", &self.generation)
            .field("report", &self.report)
            .finish()
    }
}

pub(crate) type PluginKey = (ScopeId, PluginId);

/// Cancels the caller-owned operation when its future is dropped.
///
/// A mount or reload future can be abandoned while its operation waits for a
/// dependency or while `Plugin::load` is being polled. Without this guard the
/// record would stay `PENDING` or `LOADING` with no future to drive it. The
/// guard holds the kernel state directly, so dropping the future runs the
/// cleanup synchronously; dropping a load future still cannot claim to kill
/// work a plugin started outside that future.
struct CallerOperation {
    inner: Arc<KernelInner>,
    key: PluginKey,
    operation: OperationId,
    armed: bool,
}

impl CallerOperation {
    fn new(kernel: &Kernel, key: PluginKey, operation: OperationId) -> Self {
        Self {
            inner: Arc::clone(&kernel.inner),
            key,
            operation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CallerOperation {
    fn drop(&mut self) {
        if self.armed {
            let _cancelled = self.inner.cancel_operation(&self.key, Some(self.operation));
        }
    }
}

pub(crate) struct KernelInner {
    scope: Scope,
    events: Arc<EventRegistry>,
    commit: Mutex<()>,
    plugins: Mutex<BTreeMap<PluginKey, PluginRecord>>,
    resolved_declarations: Mutex<BTreeMap<ScopeId, BTreeSet<ServiceDeclaration>>>,
    hooked_scopes: Mutex<BTreeSet<ScopeId>>,
    pending_drains: Mutex<Vec<PendingDrain>>,
    diagnostics: Arc<KernelDiagnosticsInner>,
    shutdown_complete: AtomicBool,
    shutdown_started: AtomicBool,
    shutdown: Mutex<ShutdownState>,
    shutdown_next_waiter: AtomicU64,
}

impl KernelInner {
    pub(crate) fn scope(&self) -> &Scope {
        &self.scope
    }

    pub(crate) fn events(&self) -> &EventRegistry {
        &self.events
    }

    pub(crate) fn commit_guard(&self) -> MutexGuard<'_, ()> {
        lock(&self.commit)
    }

    pub(crate) fn plugins_guard(&self) -> MutexGuard<'_, BTreeMap<PluginKey, PluginRecord>> {
        lock(&self.plugins)
    }

    pub(crate) fn pending_drains_guard(&self) -> MutexGuard<'_, Vec<PendingDrain>> {
        lock(&self.pending_drains)
    }

    pub(crate) fn shutdown_started(&self) -> bool {
        self.shutdown_started.load(Ordering::Acquire)
    }

    pub(crate) fn shutdown_phase(&self) -> (ShutdownPhase, usize, bool) {
        let state = lock(&self.shutdown);
        (state.phase, state.waiters.len(), state.work.is_some())
    }

    pub(crate) fn dropped_without_shutdown(&self) -> bool {
        self.diagnostics.dropped_without_shutdown()
    }

    pub(crate) fn skipped_drains(&self) -> Vec<KernelError> {
        self.diagnostics.skipped_drains()
    }

    /// Classifies a declaration that the provider scope does not resolve.
    ///
    /// This is the one place the kernel decides whether a missing dependency
    /// was never mounted, is declared but not active, or existed before and
    /// was revoked. The pending-operation views and the diagnostics snapshot
    /// share it so the two cannot disagree.
    pub(crate) fn pending_reason(
        &self,
        plugins: &BTreeMap<PluginKey, PluginRecord>,
        provider: &Scope,
        declaration: &ServiceDeclaration,
    ) -> PendingReason {
        if lock(&self.resolved_declarations)
            .get(&provider.id())
            .map(|resolved| resolved.contains(declaration))
            .unwrap_or(false)
        {
            return PendingReason::ProviderRevoked;
        }
        let visible = provider.visible_scope_ids();
        let declared = plugins.iter().any(|((scope, _), record)| {
            if !visible.contains(scope) {
                return false;
            }
            record
                .operation_descriptor()
                .provides()
                .contains(declaration)
        });
        if declared {
            PendingReason::ProviderNotActive
        } else {
            PendingReason::ProviderNotMounted
        }
    }

    /// Cancels records owned by `target` and synchronously revokes their
    /// activations.
    ///
    /// A scope close hook cannot await, so it revokes effects, closes the
    /// activation's private scope and records the revoked group for a later
    /// [`Kernel::drain_pending`]. `cancel_all` is used by the root hook: an
    /// ancestor close must wake every descendant operation before those child
    /// scopes run their own hooks.
    fn cleanup_scope(&self, target: ScopeId, cancel_all: bool) {
        let mut watches = Vec::new();
        let mut activations = Vec::new();
        {
            let _commit = lock(&self.commit);
            let mut plugins = lock(&self.plugins);
            if cancel_all {
                for record in plugins.values_mut() {
                    if let Some(mut operation) = record.operation.take() {
                        if let Some(watch) = operation.watch.take() {
                            watches.push(watch);
                        }
                    }
                }
            }
            let keys = plugins
                .keys()
                .filter(|key| key.0 == target)
                .cloned()
                .collect::<Vec<_>>();
            for key in keys {
                if let Some(mut record) = plugins.remove(&key) {
                    if let Some(mut operation) = record.operation.take() {
                        if let Some(watch) = operation.watch.take() {
                            watches.push(watch);
                        }
                    }
                    if let Some(activation) = record.current.take() {
                        activations.push((key, activation));
                    }
                }
            }
            let _removed = lock(&self.resolved_declarations).remove(&target);
        }

        let _removed = lock(&self.hooked_scopes).remove(&target);
        // Wakers and effect revoke callbacks run outside every kernel lock.
        for watch in watches {
            watch.cancel();
        }
        for (key, activation) in activations {
            let CurrentActivation {
                effects,
                scope,
                token,
                ..
            } = activation;
            token.revoke();
            effects.revoke();
            scope.close();
            lock(&self.pending_drains).push(PendingDrain {
                scope_id: key.0,
                plugin: key.1,
                generation: effects.generation(),
                effects,
                failures: Vec::new(),
                origin: PendingDrainOrigin::ScopeClosed,
            });
        }
    }

    /// Cancels one recorded operation, optionally requiring a specific
    /// operation identity.
    ///
    /// A caller-driven mount or reload uses this from its RAII guard: dropping
    /// the future cancels exactly the operation it started, removes a
    /// never-activated record and wakes any waiter. A missing or already
    /// completed operation is a no-op.
    fn cancel_operation(&self, key: &PluginKey, expected: Option<OperationId>) -> bool {
        let watch = {
            let _commit = lock(&self.commit);
            let mut plugins = lock(&self.plugins);
            let record = match plugins.get_mut(key) {
                Some(record) => record,
                None => return false,
            };
            let matches = record
                .operation
                .as_ref()
                .map(|operation| expected.map(|id| operation.id == id).unwrap_or(true))
                .unwrap_or(false);
            if !matches {
                return false;
            }
            let operation = match record.operation.take() {
                Some(operation) => operation,
                None => return false,
            };
            let remove_record = record.current.is_none();
            if remove_record {
                let _removed = plugins.remove(key);
            }
            operation.watch
        };
        // Wakers run outside every kernel lock: a waker may schedule an
        // executor that re-enters the kernel.
        if let Some(watch) = watch {
            watch.cancel();
        }
        true
    }

    /// Returns one background operation to the pending state after its
    /// settle future was dropped.
    fn reset_operation_drive(&self, key: &PluginKey, operation: OperationId) {
        let _commit = lock(&self.commit);
        let mut plugins = lock(&self.plugins);
        let record = match plugins.get_mut(key) {
            Some(record) => record,
            None => return,
        };
        let slot = match record.operation.as_mut() {
            Some(slot) if slot.id == operation && !slot.cancelled => slot,
            _ => return,
        };
        slot.driving = false;
        slot.waiting = false;
        slot.watch = None;
        if slot.state == PluginState::Loading {
            slot.state = PluginState::Pending;
        }
    }

    fn cancel_all_operations(&self) {
        let watches = {
            let mut plugins = lock(&self.plugins);
            let mut watches = Vec::new();
            for record in plugins.values_mut() {
                if let Some(mut operation) = record.operation.take() {
                    if let Some(watch) = operation.watch.take() {
                        watches.push(watch);
                    }
                }
            }
            watches
        };
        for watch in watches {
            watch.cancel();
        }
    }
}

impl Drop for KernelInner {
    fn drop(&mut self) {
        let graceful = self.shutdown_complete.load(Ordering::Acquire);
        self.cancel_all_operations();
        let mut plugins = lock(&self.plugins);
        let pending_drains = {
            let mut pending = lock(&self.pending_drains);
            std::mem::take(&mut *pending)
        };

        if !graceful {
            self.diagnostics
                .dropped_without_shutdown
                .store(true, Ordering::Release);
        }

        for record in plugins.values_mut() {
            if let Some(activation) = record.current.take() {
                activation.token.revoke();
                if !graceful {
                    lock(&self.diagnostics.skipped_drains).push(KernelError::drain_skipped(
                        activation.effects.plugin(),
                        activation.effects.owner(),
                        activation.effects.generation(),
                    ));
                }
                activation.effects.revoke();
                activation.scope.close();
            }
        }

        if !graceful {
            for entry in &pending_drains {
                lock(&self.diagnostics.skipped_drains).push(KernelError::drain_skipped(
                    entry.plugin.clone(),
                    entry.effects.owner(),
                    entry.effects.generation(),
                ));
            }
        }
        for entry in &pending_drains {
            entry.effects.revoke();
        }

        plugins.clear();
        // The provider scope's close hook reaches back into this state through
        // a `Weak`, so every lock must be released before it runs.
        drop(plugins);
        drop(pending_drains);
        self.scope.close();
    }
}

struct KernelDiagnosticsInner {
    dropped_without_shutdown: AtomicBool,
    skipped_drains: Mutex<Vec<KernelError>>,
}

impl KernelDiagnosticsInner {
    fn new() -> Self {
        Self {
            dropped_without_shutdown: AtomicBool::new(false),
            skipped_drains: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn dropped_without_shutdown(&self) -> bool {
        self.dropped_without_shutdown.load(Ordering::Acquire)
    }

    pub(crate) fn skipped_drains(&self) -> Vec<KernelError> {
        lock(&self.skipped_drains).clone()
    }
}

/// Restores a settle-driven operation to `PENDING` when its future is dropped
/// before it reaches a terminal outcome.
struct SettledOperationGuard {
    inner: Arc<KernelInner>,
    key: PluginKey,
    operation: OperationId,
    armed: bool,
}

impl SettledOperationGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SettledOperationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.inner.reset_operation_drive(&self.key, self.operation);
        }
    }
}

/// Owns the entries a `drain_pending` call took from the kernel.
///
/// Dropping the call before every entry completed puts the remaining groups
/// back, so a cancelled or abandoned recovery never loses a cleanup.
struct PendingDrainBatch {
    inner: Arc<KernelInner>,
    entries: VecDeque<PendingDrain>,
}

impl Drop for PendingDrainBatch {
    fn drop(&mut self) {
        if !self.entries.is_empty() {
            let mut pending = lock(&self.inner.pending_drains);
            pending.extend(std::mem::take(&mut self.entries));
        }
    }
}

/// Keeps a revoked activation's effect group recoverable while its drain runs.
struct DrainActivationGuard {
    inner: Arc<KernelInner>,
    scope_id: ScopeId,
    plugin: PluginId,
    generation: Generation,
    effects: EffectGroup,
    failures: Vec<KernelError>,
    armed: bool,
}

impl DrainActivationGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DrainActivationGuard {
    fn drop(&mut self) {
        if self.armed {
            lock(&self.inner.pending_drains).push(PendingDrain {
                scope_id: self.scope_id,
                plugin: self.plugin.clone(),
                generation: self.generation,
                effects: self.effects.clone(),
                failures: self.failures.clone(),
                origin: PendingDrainOrigin::Cancelled,
            });
        }
    }
}

/// Owns the shutdown work while this caller is the driver.
///
/// Dropping the shutdown future stops the current await and restores the work
/// and the idle phase, so another caller can resume instead of waiting on a
/// driver that no longer exists.
struct ShutdownDriver {
    inner: Arc<KernelInner>,
    work: Option<ShutdownWork>,
}

impl ShutdownDriver {
    fn work_mut(&mut self) -> Option<&mut ShutdownWork> {
        self.work.as_mut()
    }

    fn complete(&mut self) -> Vec<PluginShutdownReport> {
        let Some(mut work) = self.work.take() else {
            return Vec::new();
        };
        let reports = std::mem::take(&mut work.reports);
        let wakers = {
            let mut state = lock(&self.inner.shutdown);
            state.work = None;
            state.phase = ShutdownPhase::Complete;
            take_shutdown_waiters(&mut state)
        };
        for waker in wakers {
            waker.wake();
        }
        reports
    }

    fn restore(&mut self) {
        let Some(mut work) = self.work.take() else {
            return;
        };
        for entry in std::mem::take(&mut work.pending) {
            lock(&self.inner.pending_drains).push(entry);
        }
        let wakers = {
            let mut state = lock(&self.inner.shutdown);
            state.work = Some(work);
            state.phase = ShutdownPhase::Idle;
            take_shutdown_waiters(&mut state)
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

impl Drop for ShutdownDriver {
    fn drop(&mut self) {
        if self.work.is_some() {
            self.restore();
        }
    }
}

/// Why a revoked effect group is still recorded in the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingDrainOrigin {
    /// A drain was cancelled, or the future that drove it was dropped.
    Cancelled,
    /// A synchronous scope close revoked the activation and could not await.
    ScopeClosed,
}

pub(crate) struct PendingDrain {
    scope_id: ScopeId,
    plugin: PluginId,
    generation: Generation,
    effects: EffectGroup,
    failures: Vec<KernelError>,
    origin: PendingDrainOrigin,
}

impl PendingDrain {
    pub(crate) const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    pub(crate) fn plugin(&self) -> &PluginId {
        &self.plugin
    }

    pub(crate) const fn generation(&self) -> Generation {
        self.generation
    }

    pub(crate) const fn effects(&self) -> &EffectGroup {
        &self.effects
    }

    pub(crate) fn failures(&self) -> &[KernelError] {
        &self.failures
    }

    pub(crate) const fn origin(&self) -> PendingDrainOrigin {
        self.origin
    }
}

struct ShutdownActivation {
    scope_id: ScopeId,
    plugin: PluginId,
    owner: Option<OwnerId>,
    generation: Generation,
    effects: Option<EffectGroup>,
    plugin_instance: Option<Box<dyn Plugin>>,
    stop_failures: Vec<KernelError>,
    stopped: bool,
    covered_by_pending: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ShutdownPhase {
    #[default]
    Idle,
    Running,
    Complete,
}

#[derive(Default)]
pub(crate) struct ShutdownState {
    phase: ShutdownPhase,
    work: Option<ShutdownWork>,
    waiters: BTreeMap<u64, Waker>,
}

struct ShutdownWork {
    activations: Vec<ShutdownActivation>,
    pending: VecDeque<PendingDrain>,
    reports: Vec<PluginShutdownReport>,
    next_stop: usize,
    next_drain: usize,
}

enum ShutdownRole {
    Drive,
    Wait(ShutdownWait),
}

/// A waker registration for a caller waiting on another shutdown driver.
struct ShutdownWait {
    inner: Arc<KernelInner>,
    id: u64,
}

impl Future for ShutdownWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let mut state = lock(&this.inner.shutdown);
        if state.phase != ShutdownPhase::Running {
            let _removed = state.waiters.remove(&this.id);
            return Poll::Ready(());
        }
        let _previous = state.waiters.insert(this.id, context.waker().clone());
        if state.phase != ShutdownPhase::Running {
            let _removed = state.waiters.remove(&this.id);
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Drop for ShutdownWait {
    fn drop(&mut self) {
        let _removed = lock(&self.inner.shutdown).waiters.remove(&self.id);
    }
}

fn take_shutdown_waiters(state: &mut ShutdownState) -> Vec<Waker> {
    std::mem::take(&mut state.waiters).into_values().collect()
}

enum PluginStop {
    Completed(Result<(), KernelError>),
    Panicked(KernelError),
    Cancelled,
}

/// Runs one stop hook with panic isolation and optional cancellation.
///
/// A cancellation drops the stop future; the plugin instance is left borrowed
/// only for the duration of this call, so a resumed shutdown can run the hook
/// again.
/// Keeps a plugin instance in its shutdown slot while its stop hook runs.
struct StopInstanceGuard<'a> {
    slot: &'a mut Option<Box<dyn Plugin>>,
    instance: Option<Box<dyn Plugin>>,
}

impl Drop for StopInstanceGuard<'_> {
    fn drop(&mut self) {
        if let Some(instance) = self.instance.take() {
            *self.slot = Some(instance);
        }
    }
}

async fn stop_plugin(
    plugin: &mut Box<dyn Plugin>,
    plugin_id: &PluginId,
    generation: Generation,
    cancellation: Option<&Cancellation>,
) -> PluginStop {
    run_stop(plugin, plugin_id, generation, cancellation).await
}

/// Runs one stop hook from an option slot without losing the instance when the
/// caller drops the future.
async fn stop_plugin_in_slot(
    slot: &mut Option<Box<dyn Plugin>>,
    plugin_id: &PluginId,
    generation: Generation,
    cancellation: Option<&Cancellation>,
) -> PluginStop {
    let instance = match slot.take() {
        Some(instance) => instance,
        None => return PluginStop::Completed(Ok(())),
    };
    let mut guard = StopInstanceGuard {
        slot,
        instance: Some(instance),
    };
    let Some(plugin) = guard.instance.as_mut() else {
        return PluginStop::Completed(Ok(()));
    };
    run_stop(plugin, plugin_id, generation, cancellation).await
}

async fn run_stop(
    plugin: &mut Box<dyn Plugin>,
    plugin_id: &PluginId,
    generation: Generation,
    cancellation: Option<&Cancellation>,
) -> PluginStop {
    let future = match catch_sync(|| plugin.stop()) {
        Ok(future) => future,
        Err(_payload) => {
            return PluginStop::Panicked(KernelError::plugin_panicked(
                plugin_id.clone(),
                generation,
                PanicStage::Stop,
            ))
        }
    };
    let mut future = crate::unwind::CatchUnwind::new(future);
    let mut wait = cancellation.map(Cancellation::cancelled);
    let outcome = std::future::poll_fn(|context| {
        if let Poll::Ready(result) = Pin::new(&mut future).poll(context) {
            return Poll::Ready(Some(result));
        }
        if let Some(wait) = wait.as_mut() {
            if let Poll::Ready(()) = Pin::new(wait).poll(context) {
                return Poll::Ready(None);
            }
        }
        Poll::Pending
    })
    .await;

    match outcome {
        Some(Ok(Ok(()))) => PluginStop::Completed(Ok(())),
        Some(Ok(Err(error))) => PluginStop::Completed(Err(error)),
        Some(Err(_payload)) => PluginStop::Panicked(KernelError::plugin_panicked(
            plugin_id.clone(),
            generation,
            PanicStage::Stop,
        )),
        None => PluginStop::Cancelled,
    }
}

pub(crate) struct PluginRecord {
    provider: Scope,
    factory: Arc<dyn PluginFactory>,
    descriptor: PluginDescriptor,
    generation: Generation,
    current: Option<CurrentActivation>,
    operation: Option<OperationSlot>,
    state: PluginState,
}

impl PluginRecord {
    pub(crate) fn record_state(&self) -> PluginState {
        match (&self.current, &self.operation) {
            (Some(_), _) => PluginState::Active,
            (None, Some(operation)) => operation.state,
            (None, None) => self.state,
        }
    }

    pub(crate) fn scope_id(&self) -> ScopeId {
        self.provider.id()
    }

    pub(crate) fn provider(&self) -> &Scope {
        &self.provider
    }

    pub(crate) fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    /// Returns the descriptor the kernel currently evaluates for dependencies.
    pub(crate) fn operation_descriptor(&self) -> &PluginDescriptor {
        self.operation
            .as_ref()
            .map(|operation| &operation.descriptor)
            .unwrap_or(&self.descriptor)
    }

    pub(crate) fn stored_state(&self) -> PluginState {
        self.state
    }

    pub(crate) fn current_activation(&self) -> Option<&CurrentActivation> {
        self.current.as_ref()
    }

    pub(crate) fn operation_slot(&self) -> Option<&OperationSlot> {
        self.operation.as_ref()
    }

    pub(crate) fn private_scope_id(&self) -> Option<ScopeId> {
        self.current
            .as_ref()
            .map(|current| current.private_scope_id())
    }

    fn handle(&self) -> PluginHandle {
        let generation = match &self.current {
            Some(current) => current.generation,
            None => self.generation,
        };
        PluginHandle {
            scope_id: self.provider.id(),
            plugin: self.descriptor.id(),
            version: self.descriptor.version(),
            generation,
            state: self.record_state(),
        }
    }
}

impl CurrentActivation {
    pub(crate) const fn owner(&self) -> OwnerId {
        self.owner
    }

    pub(crate) const fn generation(&self) -> Generation {
        self.generation
    }

    pub(crate) fn effects(&self) -> &EffectGroup {
        &self.effects
    }

    pub(crate) fn private_scope_id(&self) -> ScopeId {
        self.scope.id()
    }
}

pub(crate) struct CurrentActivation {
    plugin: Box<dyn Plugin>,
    owner: OwnerId,
    generation: Generation,
    scope: Scope,
    effects: EffectGroup,
    token: Arc<ActivationToken>,
    events: Vec<EventSubscription>,
    providers: BTreeMap<ServiceDeclaration, Generation>,
}

pub(crate) struct OperationSlot {
    id: OperationId,
    kind: OperationKind,
    generation: Generation,
    state: PluginState,
    factory: Arc<dyn PluginFactory>,
    descriptor: PluginDescriptor,
    excluded_owner: Option<OwnerId>,
    driving: bool,
    waiting: bool,
    initial_check: bool,
    cancelled: bool,
    watch: Option<Arc<WatchShared>>,
    missing: Vec<PendingDependency>,
}

impl OperationSlot {
    pub(crate) const fn id(&self) -> OperationId {
        self.id
    }

    pub(crate) const fn kind(&self) -> OperationKind {
        self.kind
    }

    pub(crate) const fn generation(&self) -> Generation {
        self.generation
    }

    pub(crate) const fn state(&self) -> PluginState {
        self.state
    }

    pub(crate) fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    pub(crate) fn missing(&self) -> &[PendingDependency] {
        &self.missing
    }

    fn new(
        id: OperationId,
        kind: OperationKind,
        generation: Generation,
        factory: Arc<dyn PluginFactory>,
        descriptor: PluginDescriptor,
        excluded_owner: Option<OwnerId>,
    ) -> Self {
        Self {
            id,
            kind,
            generation,
            state: PluginState::Pending,
            factory,
            descriptor,
            excluded_owner,
            driving: false,
            waiting: false,
            initial_check: true,
            cancelled: false,
            watch: None,
            missing: Vec::new(),
        }
    }
}

fn known_descriptors(
    plugins: &BTreeMap<PluginKey, PluginRecord>,
    provider: &Scope,
) -> BTreeMap<PluginKey, PluginDescriptor> {
    let visible = provider.visible_scope_ids();
    plugins
        .iter()
        .filter(|((scope, _), _)| visible.contains(scope))
        .map(|(key, record)| {
            let descriptor = record
                .operation
                .as_ref()
                .map(|operation| operation.descriptor.clone())
                .unwrap_or_else(|| record.descriptor.clone());
            (key.clone(), descriptor)
        })
        .collect()
}

fn required_names(descriptor: &PluginDescriptor) -> BTreeSet<KernelName> {
    descriptor
        .requires()
        .iter()
        .map(|declaration| declaration.name_value().clone())
        .collect()
}

fn unique_requires(descriptor: &PluginDescriptor) -> Vec<ServiceDeclaration> {
    let mut unique = BTreeSet::new();
    unique.extend(descriptor.requires().iter().cloned());
    unique.into_iter().collect()
}

fn wrap_publication_error(
    plugin: PluginId,
    generation: Generation,
    error: KernelError,
) -> KernelError {
    match error {
        KernelError::PluginLoadFailed { .. } | KernelError::OperationCancelled { .. } => error,
        other => KernelError::plugin_load_failed(plugin, generation, other, Vec::new()),
    }
}

fn stop_only_report(
    plugin: PluginId,
    owner: Option<OwnerId>,
    generation: Generation,
    stop_failures: Vec<KernelError>,
) -> Option<DrainReport> {
    let owner = owner?;
    let mut report = DrainReport::new(plugin, owner, generation);
    for failure in stop_failures {
        report.push_failure(failure);
    }
    if report.is_clean() {
        None
    } else {
        Some(report)
    }
}

async fn drain_effects(effects: &EffectGroup, cancellation: Option<&Cancellation>) -> DrainOutcome {
    match cancellation {
        Some(cancellation) => effects.drain_with_cancellation(cancellation).await,
        None => DrainOutcome::Completed(effects.drain().await),
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
