//! Typed, scoped live events.
//!
//! An event is identified by a stable name, a payload Rust type and a
//! [`DispatchMode`], all three carried by one [`EventKey`]. A handler registered
//! with a shape that does not match the key's mode is rejected with
//! [`KernelErrorCode::EventModeMismatch`](crate::KernelErrorCode::EventModeMismatch),
//! so a dispatcher never has to guess what a handler returns.
//!
//! # Lifecycle
//!
//! A subscription belongs to an [`EffectGroup`](crate::EffectGroup) or to an
//! [`EventSubscription`] handle:
//!
//! - during `Plugin::load` a subscription is *staged*: it is registered so it
//!   can be revoked with the rest of the activation, but a dispatch never sees
//!   it;
//! - a successful commit publishes the staged subscriptions together with the
//!   activation's services, in the same transaction;
//! - after `ACTIVE`, a new subscription is published immediately and joins the
//!   current effect group;
//! - revoke closes the subscription synchronously and drain waits for the
//!   handlers that were already running.
//!
//! [`EventSubscription::close`] and `Drop` both remove the subscription from
//! future dispatches immediately. Handlers that were already invoked keep
//! running, and a drain or [`EventSubscription::closed`] wait observes their
//! [`HandlerLease`] until it is released. If a handler never completes, the
//! wait never claims that the subscription was cleaned up.
//!
//! # Dispatch
//!
//! Dispatch is sequential in subscription order, so a slow handler delays the
//! next one: that is the backpressure model. Handlers run outside every
//! registry, graph and commit lock, and the kernel never spawns a task. A
//! [`DispatchMode::Notify`] chain collects or stops on observer errors, a
//! [`DispatchMode::Transform`] chain passes the replaced payload to the next
//! handler, and an [`DispatchMode::Intercept`] chain can `Stop` the normal
//! path. An interceptor that fails stops the path and reports the failure; it
//! never falls through to the caller's default action.
//!
//! A handler panic is isolated with [`std::panic::catch_unwind`] at both the
//! handler construction and every poll. A notify chain records it as an
//! observer failure and applies its [`ObserverErrorPolicy`]; a transform or
//! intercept chain stops and returns
//! [`KernelErrorCode::EventHandlerPanicked`](crate::KernelErrorCode::EventHandlerPanicked).
//! The panic payload is discarded instead of being copied into the error.
//!
//! A handler that must retire its own activation calls
//! [`EventHandlerContext::request_owner_unload`] and returns. The request is
//! executed by the kernel after the dispatch releases the handler lease;
//! unloading the owner synchronously from the handler is unsupported because
//! it would wait for that same lease.
//!
//! # Scope
//!
//! A subscription is [`SubscriptionScope::Exact`] by default: it receives only
//! events emitted in that scope. [`SubscriptionScope::Subtree`] extends it to
//! descendants and is always explicit. Nothing is global, and a closed scope
//! revokes the subscriptions anchored at it.

use std::any::{type_name, Any, TypeId};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::cancel::Cancellation;
use crate::error::KernelError;
use crate::id::{EventId, Generation, KernelName, OwnerId, PluginId, ScopeId, SubscriptionId};
use crate::lifecycle::ActivationToken;
use crate::scope::Scope;
use crate::service::LeaseState;
use crate::unwind::{catch_sync, CatchUnwind};

/// The largest nesting depth a single event chain may reach by default.
///
/// A dispatch that would exceed the limit of its key fails with
/// [`KernelErrorCode::EventReentrancyLimit`](crate::KernelErrorCode::EventReentrancyLimit)
/// instead of recursing until the handler stack overflows.
pub const DEFAULT_MAX_EVENT_DEPTH: u32 = 16;

/// How a handler chain treats the payload it is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DispatchMode {
    /// Observers run in order and cannot change the payload or stop dispatch.
    Notify,
    /// Handlers replace the payload for the next handler.
    Transform,
    /// Handlers can replace the payload and stop the normal path.
    Intercept,
}

impl DispatchMode {
    /// Returns the stable lowercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Notify => "notify",
            Self::Transform => "transform",
            Self::Intercept => "intercept",
        }
    }
}

impl fmt::Display for DispatchMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// How a [`DispatchMode::Notify`] chain treats a failing observer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObserverErrorPolicy {
    /// Record the failure, run the remaining observers and report everything.
    #[default]
    Collect,
    /// Stop at the first failure. The failure is still reported.
    FailFast,
}

/// Which nesting a key permits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReentrancyPolicy {
    /// Allow any nesting up to [`EventSpec::max_depth`].
    #[default]
    AllowNested,
    /// Reject a dispatch of the same key while that key is already on the
    /// path, which is the usual cause of an `A -> B -> A` handler loop.
    RejectSameEvent,
}

/// The fixed dispatch contract of one event key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventSpec {
    mode: DispatchMode,
    observer_error: ObserverErrorPolicy,
    reentrancy: ReentrancyPolicy,
    max_depth: u32,
}

impl EventSpec {
    /// Creates a spec for `mode` with collect-and-continue observer errors,
    /// nested dispatch allowed and the default depth limit.
    pub const fn new(mode: DispatchMode) -> Self {
        Self {
            mode,
            observer_error: ObserverErrorPolicy::Collect,
            reentrancy: ReentrancyPolicy::AllowNested,
            max_depth: DEFAULT_MAX_EVENT_DEPTH,
        }
    }

    /// Creates a notify spec.
    pub const fn notify() -> Self {
        Self::new(DispatchMode::Notify)
    }

    /// Creates a transform spec.
    pub const fn transform() -> Self {
        Self::new(DispatchMode::Transform)
    }

    /// Creates an intercept spec.
    pub const fn intercept() -> Self {
        Self::new(DispatchMode::Intercept)
    }

    /// Selects the observer error policy used by a notify chain.
    pub const fn with_observer_error(mut self, policy: ObserverErrorPolicy) -> Self {
        self.observer_error = policy;
        self
    }

    /// Selects the reentrancy policy.
    pub const fn with_reentrancy(mut self, policy: ReentrancyPolicy) -> Self {
        self.reentrancy = policy;
        self
    }

    /// Sets the maximum nesting depth of a chain started by this key.
    pub const fn with_max_depth(mut self, max_depth: u32) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Returns the dispatch mode.
    pub const fn mode(self) -> DispatchMode {
        self.mode
    }

    /// Returns the observer error policy.
    pub const fn observer_error(self) -> ObserverErrorPolicy {
        self.observer_error
    }

    /// Returns the reentrancy policy.
    pub const fn reentrancy(self) -> ReentrancyPolicy {
        self.reentrancy
    }

    /// Returns the maximum nesting depth.
    pub const fn max_depth(self) -> u32 {
        self.max_depth
    }
}

/// The identity and dispatch contract of one event type.
///
/// `T` is the payload type. Broadcast shares the payload through an [`Arc`], so
/// `T` does not need to be [`Clone`]. Two keys with the same name and different
/// payload types are different events; the registry keeps them apart instead of
/// failing at dispatch time.
///
/// The key is `Clone` rather than `Copy` because a runtime-created name owns
/// or shares its text. [`EventKey::new`] and the mode shorthands remain
/// `const fn` for built-in static names; [`EventKey::from_name`] accepts a
/// [`String`] or [`std::sync::Arc<str>`].
pub struct EventKey<T: Send + Sync + 'static> {
    name: KernelName,
    spec: EventSpec,
    marker: PhantomData<fn() -> T>,
}

impl<T: Send + Sync + 'static> EventKey<T> {
    /// Creates a key for a `'static` `name` with an explicit dispatch contract.
    pub const fn new(name: &'static str, spec: EventSpec) -> Self {
        Self {
            name: KernelName::new(name),
            spec,
            marker: PhantomData,
        }
    }

    /// Creates a key from any name representation and dispatch contract.
    pub fn from_name(name: impl Into<KernelName>, spec: EventSpec) -> Self {
        Self {
            name: name.into(),
            spec,
            marker: PhantomData,
        }
    }

    /// Creates a [`DispatchMode::Notify`] key.
    pub const fn notify(name: &'static str) -> Self {
        Self::new(name, EventSpec::notify())
    }

    /// Creates a dynamic [`DispatchMode::Notify`] key.
    pub fn notify_named(name: impl Into<KernelName>) -> Self {
        Self::from_name(name, EventSpec::notify())
    }

    /// Creates a [`DispatchMode::Transform`] key.
    pub const fn transform(name: &'static str) -> Self {
        Self::new(name, EventSpec::transform())
    }

    /// Creates a dynamic [`DispatchMode::Transform`] key.
    pub fn transform_named(name: impl Into<KernelName>) -> Self {
        Self::from_name(name, EventSpec::transform())
    }

    /// Creates a [`DispatchMode::Intercept`] key.
    pub const fn intercept(name: &'static str) -> Self {
        Self::new(name, EventSpec::intercept())
    }

    /// Creates a dynamic [`DispatchMode::Intercept`] key.
    pub fn intercept_named(name: impl Into<KernelName>) -> Self {
        Self::from_name(name, EventSpec::intercept())
    }

    /// Returns the stable event name.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Returns the dispatch contract.
    pub const fn spec(&self) -> EventSpec {
        self.spec
    }

    /// Returns the dispatch mode.
    pub const fn mode(&self) -> DispatchMode {
        self.spec.mode
    }

    /// Returns the payload Rust type name, used in diagnostics.
    pub fn type_name(&self) -> &'static str {
        type_name::<T>()
    }

    pub(crate) fn event_type(&self) -> EventTypeId {
        EventTypeId {
            name: self.name.clone(),
            type_id: TypeId::of::<T>(),
        }
    }
}

impl<T: Send + Sync + 'static> Clone for EventKey<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            spec: self.spec,
            marker: PhantomData,
        }
    }
}

impl<T: Send + Sync + 'static> PartialEq for EventKey<T> {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.mode() == other.mode()
    }
}

impl<T: Send + Sync + 'static> Eq for EventKey<T> {}

impl<T: Send + Sync + 'static> fmt::Debug for EventKey<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventKey")
            .field("name", &self.name)
            .field("payload", &self.type_name())
            .field("spec", &self.spec)
            .finish()
    }
}

/// One event on a dispatch path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventPathNode {
    event: EventId,
    name: KernelName,
    type_id: TypeId,
}

impl EventPathNode {
    /// Returns the identity of the event at this position.
    pub const fn event_id(&self) -> EventId {
        self.event
    }

    /// Returns the stable event name.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Returns the payload type identity.
    pub const fn payload_type(&self) -> TypeId {
        self.type_id
    }
}

/// The ancestry of one dispatched event.
///
/// The trace is data, not thread-local state, so a handler future may move
/// between threads without losing its path. A root event has depth `0` and no
/// parent; a child event emitted from a handler records the emitting event as
/// its parent and appends one node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventTrace {
    root: EventId,
    parent: Option<EventId>,
    nodes: Vec<EventPathNode>,
}

impl EventTrace {
    fn root_of(event: EventId, name: KernelName, type_id: TypeId) -> Self {
        Self {
            root: event,
            parent: None,
            nodes: vec![EventPathNode {
                event,
                name,
                type_id,
            }],
        }
    }

    fn child_of(&self, event: EventId, name: KernelName, type_id: TypeId) -> Self {
        let mut nodes = self.nodes.clone();
        nodes.push(EventPathNode {
            event,
            name,
            type_id,
        });
        Self {
            root: self.root,
            parent: Some(self.current_event()),
            nodes,
        }
    }

    fn current_event(&self) -> EventId {
        match self.nodes.last() {
            Some(node) => node.event,
            None => self.root,
        }
    }

    /// Returns the identity of the root event.
    pub const fn root(&self) -> EventId {
        self.root
    }

    /// Returns the identity of the event that emitted this one.
    pub const fn parent(&self) -> Option<EventId> {
        self.parent
    }

    /// Returns every event on the path, from root to the current event.
    pub fn path(&self) -> &[EventPathNode] {
        &self.nodes
    }

    /// Returns the nesting depth of the current event; a root event is `0`.
    pub fn depth(&self) -> u32 {
        self.nodes.len().saturating_sub(1) as u32
    }

    fn contains<T: Send + Sync + 'static>(&self, key: &EventKey<T>) -> bool {
        let wanted = key.event_type();
        self.nodes
            .iter()
            .any(|node| node.name == wanted.name && node.type_id == wanted.type_id)
    }
}

/// The event data presented to one handler invocation.
///
/// Transform and intercept handlers that replace the payload do not receive a
/// new envelope: the identity, scope and trace belong to the event, and the
/// payload is the value the previous handler produced.
pub struct EventEnvelope<T: Send + Sync + 'static> {
    event_id: EventId,
    key: EventKey<T>,
    payload: Arc<T>,
    scope_id: ScopeId,
    owner: Option<OwnerId>,
    generation: Option<Generation>,
    sequence: u64,
    trace: EventTrace,
}

impl<T: Send + Sync + 'static> EventEnvelope<T> {
    /// Returns the identity of this event.
    pub const fn event_id(&self) -> EventId {
        self.event_id
    }

    /// Returns the key the event was emitted with.
    pub fn key(&self) -> EventKey<T> {
        self.key.clone()
    }

    /// Returns the current payload.
    pub fn payload(&self) -> &Arc<T> {
        &self.payload
    }

    /// Returns the scope the event was emitted in.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the activation that emitted the event, if a plugin did.
    pub const fn owner_id(&self) -> Option<OwnerId> {
        self.owner
    }

    /// Returns the generation that emitted the event, if a plugin did.
    pub const fn generation(&self) -> Option<Generation> {
        self.generation
    }

    /// Returns the dispatch sequence number of this event.
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns the dispatch trace.
    pub const fn trace(&self) -> &EventTrace {
        &self.trace
    }
}

impl<T: Send + Sync + 'static> Clone for EventEnvelope<T> {
    fn clone(&self) -> Self {
        Self {
            event_id: self.event_id,
            key: self.key.clone(),
            payload: Arc::clone(&self.payload),
            scope_id: self.scope_id,
            owner: self.owner,
            generation: self.generation,
            sequence: self.sequence,
            trace: self.trace.clone(),
        }
    }
}

impl<T: Send + Sync + 'static> fmt::Debug for EventEnvelope<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventEnvelope")
            .field("event", &self.event_id)
            .field("key", &self.key)
            .field("scope", &self.scope_id)
            .field("owner", &self.owner)
            .field("generation", &self.generation)
            .field("sequence", &self.sequence)
            .field("trace", &self.trace)
            .finish_non_exhaustive()
    }
}

/// The future returned by a [`DispatchMode::Notify`] handler.
pub type NotifyHandlerFuture =
    Pin<Box<dyn Future<Output = Result<(), KernelError>> + Send + 'static>>;

/// The future returned by a [`DispatchMode::Transform`] handler.
pub type TransformHandlerFuture<T> =
    Pin<Box<dyn Future<Output = Result<Arc<T>, KernelError>> + Send + 'static>>;

/// The future returned by a [`DispatchMode::Intercept`] handler.
pub type InterceptHandlerFuture<T> =
    Pin<Box<dyn Future<Output = Result<InterceptDecision<T>, KernelError>> + Send + 'static>>;

/// What an [`DispatchMode::Intercept`] handler decided.
pub enum InterceptDecision<T: Send + Sync + 'static> {
    /// Pass the (possibly replaced) payload to the next handler.
    Continue(Arc<T>),
    /// Stop the normal path. Later handlers do not run.
    Stop(Arc<T>),
}

impl<T: Send + Sync + 'static> InterceptDecision<T> {
    /// Returns whether the decision stops the normal path.
    pub const fn is_stop(&self) -> bool {
        matches!(self, Self::Stop(_))
    }

    /// Returns the payload the decision carries.
    pub fn payload(&self) -> &Arc<T> {
        match self {
            Self::Continue(payload) | Self::Stop(payload) => payload,
        }
    }
}

impl<T: Send + Sync + 'static> fmt::Debug for InterceptDecision<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Continue(_) => formatter.write_str("Continue"),
            Self::Stop(_) => formatter.write_str("Stop"),
        }
    }
}

/// Where a subscription receives events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SubscriptionScope {
    /// Only events emitted in exactly this scope. This is the default.
    Exact(ScopeId),
    /// Events emitted in this scope and in its descendants, but never in an
    /// ancestor or a sibling.
    Subtree(ScopeId),
}

impl SubscriptionScope {
    /// Returns the scope the subscription is anchored at.
    pub const fn anchor(self) -> ScopeId {
        match self {
            Self::Exact(scope) | Self::Subtree(scope) => scope,
        }
    }

    fn matches(self, scope: &Scope) -> bool {
        match self {
            Self::Exact(anchor) => scope.id() == anchor,
            Self::Subtree(anchor) => scope.is_within(anchor),
        }
    }

    /// Returns the stable spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exact(_) => "exact",
            Self::Subtree(_) => "subtree",
        }
    }
}

/// The outcome of one dispatch.
///
/// `payload` is the final payload: unchanged for notify, the last replacement
/// for transform, and the stopper's payload for intercept. `failures` contains
/// every observer failure collected by a notify chain, in order.
pub struct EventReport<T: Send + Sync + 'static> {
    key: EventKey<T>,
    event_id: EventId,
    scope_id: ScopeId,
    invoked: usize,
    failures: Vec<KernelError>,
    payload: Arc<T>,
    stopped: bool,
}

impl<T: Send + Sync + 'static> EventReport<T> {
    /// Returns the key the event was emitted with.
    pub fn key(&self) -> EventKey<T> {
        self.key.clone()
    }

    /// Returns the identity of the dispatched event.
    pub const fn event_id(&self) -> EventId {
        self.event_id
    }

    /// Returns the scope the event was emitted in.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the number of handler invocations that completed.
    pub const fn invoked(&self) -> usize {
        self.invoked
    }

    /// Returns every observer failure collected by the chain.
    pub fn failures(&self) -> &[KernelError] {
        &self.failures
    }

    /// Returns the final payload.
    pub fn payload(&self) -> &Arc<T> {
        &self.payload
    }

    /// Returns whether an interceptor stopped the normal path.
    pub const fn stopped(&self) -> bool {
        self.stopped
    }
}

impl<T: Send + Sync + 'static> fmt::Debug for EventReport<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventReport")
            .field("key", &self.key)
            .field("event", &self.event_id)
            .field("scope", &self.scope_id)
            .field("invoked", &self.invoked)
            .field("failures", &self.failures)
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

/// The restricted view a handler receives for one invocation.
///
/// The context carries immutable event metadata, the optional cancellation of
/// the dispatch and the ability to emit a child event. It cannot register
/// subscriptions or reach another activation's scope, and a context belonging
/// to a retired generation can no longer emit.
///
/// # Unloading the handler's own activation
///
/// A handler must not synchronously unload the activation that owns it. The
/// unload drains the activation's effect group, which waits for the handler
/// lease the caller is still holding, so such a call deadlocks itself. Call
/// [`EventHandlerContext::request_owner_unload`] instead: the kernel records
/// the request and performs the unload after the dispatch returns and the
/// handler lease is released.
pub struct EventHandlerContext {
    meta: EventMeta,
    registry: Arc<EventRegistry>,
    liveness: HandlerLiveness,
    cancellation: Option<Cancellation>,
}

#[derive(Clone)]
pub(crate) enum HandlerLiveness {
    Host,
    Activation {
        token: Arc<ActivationToken>,
        effects: crate::effect::EffectGroup,
        plugin: PluginId,
    },
}

impl HandlerLiveness {
    pub(crate) const fn host() -> Self {
        Self::Host
    }

    fn check(&self) -> Result<(), KernelError> {
        match self {
            Self::Host => Ok(()),
            Self::Activation {
                token,
                effects,
                plugin,
            } => {
                if token.is_live() && effects.state() == crate::effect::EffectGroupState::Active {
                    Ok(())
                } else {
                    Err(KernelError::stale_generation(
                        plugin.clone(),
                        token.owner(),
                        token.generation(),
                    ))
                }
            }
        }
    }

    fn identity(&self) -> (Option<OwnerId>, Option<Generation>) {
        match self {
            Self::Host => (None, None),
            Self::Activation { token, .. } => (Some(token.owner()), Some(token.generation())),
        }
    }
}

/// One deferred unload requested by a running handler.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HandlerUnloadRequest {
    plugin: PluginId,
    owner: OwnerId,
    generation: Generation,
}

impl HandlerUnloadRequest {
    pub(crate) fn plugin(&self) -> PluginId {
        self.plugin.clone()
    }

    pub(crate) const fn owner(&self) -> OwnerId {
        self.owner
    }

    pub(crate) const fn generation(&self) -> Generation {
        self.generation
    }
}

impl EventHandlerContext {
    /// Returns the identity of the event being handled.
    pub const fn event_id(&self) -> EventId {
        self.meta.event_id
    }

    /// Returns the stable event name.
    pub fn event_name(&self) -> &str {
        self.meta.name.as_str()
    }

    /// Returns the scope the event was emitted in.
    pub const fn scope_id(&self) -> ScopeId {
        self.meta.scope_id
    }

    /// Returns the activation that emitted the event, if a plugin did.
    pub const fn owner_id(&self) -> Option<OwnerId> {
        self.meta.owner
    }

    /// Returns the generation that emitted the event, if a plugin did.
    pub const fn generation(&self) -> Option<Generation> {
        self.meta.generation
    }

    /// Returns the dispatch sequence number.
    pub const fn sequence(&self) -> u64 {
        self.meta.sequence
    }

    /// Returns the dispatch trace of the event being handled.
    pub const fn trace(&self) -> &EventTrace {
        &self.meta.trace
    }

    /// Returns whether the dispatch has been cancelled.
    ///
    /// A running handler is never interrupted. It cooperates by checking this
    /// value, or by waiting on [`EventHandlerContext::cancellation`].
    pub fn is_cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .map(Cancellation::is_cancelled)
            .unwrap_or(false)
    }

    /// Returns the dispatch cancellation token, if the emitter supplied one.
    pub const fn cancellation(&self) -> Option<&Cancellation> {
        self.cancellation.as_ref()
    }

    /// Requests that the kernel unload the activation this handler belongs to.
    ///
    /// The request is queued, not executed inline: the kernel runs the unload
    /// after the current dispatch returns and every handler lease is released.
    /// This is the supported way for a handler to retire its own owner; calling
    /// [`Kernel::unload`](crate::Kernel::unload) synchronously from a handler
    /// is not supported because it waits for the handler's own lease.
    ///
    /// Returns `true` when the request was queued. A host handler has no owning
    /// activation and a stale activation cannot request an unload, so both
    /// return `false` without queuing anything. A host that emits only through
    /// plugin contexts drives the queued request by calling
    /// [`Kernel::settle_pending`](crate::Kernel::settle_pending) or by emitting
    /// at the kernel boundary.
    pub fn request_owner_unload(&self) -> bool {
        let HandlerLiveness::Activation { token, plugin, .. } = &self.liveness else {
            return false;
        };
        if !token.is_live() {
            return false;
        }
        let request = HandlerUnloadRequest {
            plugin: plugin.clone(),
            owner: token.owner(),
            generation: token.generation(),
        };
        let _inserted = mutex_lock(&self.registry.unload_requests).insert(request);
        true
    }

    /// Emits a child event in the same scope.
    ///
    /// The child inherits the root and the whole path, so a handler loop can
    /// be diagnosed. Emitting through a kernel or plugin handle instead starts a
    /// new root and does not claim any parent relationship.
    pub async fn emit<T: Send + Sync + 'static>(
        &self,
        key: EventKey<T>,
        payload: Arc<T>,
    ) -> Result<EventReport<T>, KernelError> {
        self.liveness.check()?;
        let scope = self.meta.scope.clone();
        let (owner, generation) = self.liveness.identity();
        let emitter = Emitter {
            scope,
            owner,
            generation,
        };
        self.registry
            .dispatch(
                key,
                emitter,
                payload,
                Some(&self.meta.trace),
                self.cancellation.clone(),
            )
            .await
    }
}

impl fmt::Debug for EventHandlerContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventHandlerContext")
            .field("event", &self.meta.event_id)
            .field("name", &self.meta.name)
            .field("scope", &self.meta.scope_id)
            .field("owner", &self.meta.owner)
            .field("generation", &self.meta.generation)
            .field("sequence", &self.meta.sequence)
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct EventMeta {
    event_id: EventId,
    name: KernelName,
    scope_id: ScopeId,
    owner: Option<OwnerId>,
    generation: Option<Generation>,
    sequence: u64,
    trace: EventTrace,
    scope: Scope,
}

/// Who is emitting an event.
pub(crate) struct Emitter {
    pub(crate) scope: Scope,
    pub(crate) owner: Option<OwnerId>,
    pub(crate) generation: Option<Generation>,
}

impl Emitter {
    /// Creates an emitter for a host-level event with no owning activation.
    pub(crate) fn host(scope: Scope) -> Self {
        Self {
            scope,
            owner: None,
            generation: None,
        }
    }

    /// Creates an emitter for one activation.
    pub(crate) fn activation(scope: Scope, token: &Arc<ActivationToken>) -> Self {
        Self {
            scope,
            owner: Some(token.owner()),
            generation: Some(token.generation()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct EventTypeId {
    name: KernelName,
    type_id: TypeId,
}

pub(crate) type ErasedPayload = Arc<dyn Any + Send + Sync>;

struct ErasedEnvelope {
    event_id: EventId,
    event: EventTypeId,
    spec: EventSpec,
    payload: ErasedPayload,
    scope_id: ScopeId,
    owner: Option<OwnerId>,
    generation: Option<Generation>,
    sequence: u64,
    trace: EventTrace,
}

impl ErasedEnvelope {
    fn typed<T: Send + Sync + 'static>(self) -> Result<(EventEnvelope<T>, Arc<T>), KernelError> {
        let payload = match Arc::clone(&self.payload).downcast::<T>() {
            Ok(payload) => payload,
            Err(_) => {
                return Err(KernelError::internal_state(
                    "an event registration was dispatched with a payload of another type",
                ));
            }
        };
        let envelope = EventEnvelope {
            event_id: self.event_id,
            key: EventKey::from_name(self.event.name.clone(), self.spec),
            payload: Arc::clone(&payload),
            scope_id: self.scope_id,
            owner: self.owner,
            generation: self.generation,
            sequence: self.sequence,
            trace: self.trace,
        };
        Ok((envelope, payload))
    }
}

struct HandlerStep {
    payload: ErasedPayload,
    stop: bool,
}

type ErasedHandlerFuture =
    Pin<Box<dyn Future<Output = Result<HandlerStep, KernelError>> + Send + 'static>>;

trait ErasedHandler: Send + Sync {
    fn invoke(&self, envelope: ErasedEnvelope, context: EventHandlerContext)
        -> ErasedHandlerFuture;
}

struct NotifyHandlerAdapter<T, F>
where
    T: Send + Sync + 'static,
    F: Fn(EventEnvelope<T>, EventHandlerContext) -> NotifyHandlerFuture + Send + Sync + 'static,
{
    handler: Arc<F>,
    marker: PhantomData<fn() -> T>,
}

impl<T, F> ErasedHandler for NotifyHandlerAdapter<T, F>
where
    T: Send + Sync + 'static,
    F: Fn(EventEnvelope<T>, EventHandlerContext) -> NotifyHandlerFuture + Send + Sync + 'static,
{
    fn invoke(
        &self,
        envelope: ErasedEnvelope,
        context: EventHandlerContext,
    ) -> ErasedHandlerFuture {
        let handler = Arc::clone(&self.handler);
        Box::pin(async move {
            let (typed, payload) = envelope.typed::<T>()?;
            handler(typed, context).await?;
            Ok(HandlerStep {
                payload: erase(payload),
                stop: false,
            })
        })
    }
}

struct TransformHandlerAdapter<T, F>
where
    T: Send + Sync + 'static,
    F: Fn(EventEnvelope<T>, EventHandlerContext) -> TransformHandlerFuture<T>
        + Send
        + Sync
        + 'static,
{
    handler: Arc<F>,
    marker: PhantomData<fn() -> T>,
}

impl<T, F> ErasedHandler for TransformHandlerAdapter<T, F>
where
    T: Send + Sync + 'static,
    F: Fn(EventEnvelope<T>, EventHandlerContext) -> TransformHandlerFuture<T>
        + Send
        + Sync
        + 'static,
{
    fn invoke(
        &self,
        envelope: ErasedEnvelope,
        context: EventHandlerContext,
    ) -> ErasedHandlerFuture {
        let handler = Arc::clone(&self.handler);
        Box::pin(async move {
            let (typed, _payload) = envelope.typed::<T>()?;
            let replaced = handler(typed, context).await?;
            Ok(HandlerStep {
                payload: erase(replaced),
                stop: false,
            })
        })
    }
}

struct InterceptHandlerAdapter<T, F>
where
    T: Send + Sync + 'static,
    F: Fn(EventEnvelope<T>, EventHandlerContext) -> InterceptHandlerFuture<T>
        + Send
        + Sync
        + 'static,
{
    handler: Arc<F>,
    marker: PhantomData<fn() -> T>,
}

impl<T, F> ErasedHandler for InterceptHandlerAdapter<T, F>
where
    T: Send + Sync + 'static,
    F: Fn(EventEnvelope<T>, EventHandlerContext) -> InterceptHandlerFuture<T>
        + Send
        + Sync
        + 'static,
{
    fn invoke(
        &self,
        envelope: ErasedEnvelope,
        context: EventHandlerContext,
    ) -> ErasedHandlerFuture {
        let handler = Arc::clone(&self.handler);
        Box::pin(async move {
            let (typed, _payload) = envelope.typed::<T>()?;
            let decision = handler(typed, context).await?;
            let (payload, stop) = match decision {
                InterceptDecision::Continue(payload) => (payload, false),
                InterceptDecision::Stop(payload) => (payload, true),
            };
            Ok(HandlerStep {
                payload: erase(payload),
                stop,
            })
        })
    }
}

/// One subscription stored in the registry.
pub(crate) struct EventRegistration {
    id: SubscriptionId,
    event: EventTypeId,
    mode: DispatchMode,
    scope: SubscriptionScope,
    owner: Option<OwnerId>,
    generation: Option<Generation>,
    sequence: u64,
    handler: Box<dyn ErasedHandler>,
    liveness: HandlerLiveness,
    lease: Arc<LeaseState>,
    published: AtomicBool,
    closed: AtomicBool,
}

impl EventRegistration {
    /// Returns the subscription identity.
    pub(crate) const fn id(&self) -> SubscriptionId {
        self.id
    }

    /// Returns the stable event name.
    pub(crate) fn event_name(&self) -> &str {
        self.event.name.as_str()
    }

    /// Returns the stable event name as the shared kernel identity.
    pub(crate) fn event(&self) -> &KernelName {
        &self.event.name
    }

    /// Returns the dispatch mode.
    pub(crate) const fn mode(&self) -> DispatchMode {
        self.mode
    }

    /// Returns the target scope of the subscription.
    pub(crate) const fn scope(&self) -> SubscriptionScope {
        self.scope
    }

    /// Returns the owning activation.
    pub(crate) const fn owner(&self) -> Option<OwnerId> {
        self.owner
    }

    /// Returns the owning generation.
    pub(crate) const fn generation(&self) -> Option<Generation> {
        self.generation
    }

    /// Returns the registration sequence that fixes dispatch order.
    pub(crate) const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns whether the subscription is visible to dispatches.
    pub(crate) fn is_published(&self) -> bool {
        self.published.load(Ordering::Acquire)
    }

    /// Returns whether the subscription has been closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Returns the number of handlers currently running for this subscription.
    pub(crate) fn active_handler_count(&self) -> usize {
        self.lease.active_count()
    }

    pub(crate) fn lease_state(&self) -> &Arc<LeaseState> {
        &self.lease
    }

    pub(crate) fn lease_wait(&self) -> crate::service::LeaseWait {
        self.lease.wait()
    }

    fn is_dispatchable(&self) -> bool {
        self.is_published() && !self.is_closed()
    }

    fn publish(&self) {
        self.published.store(true, Ordering::Release);
    }

    /// Closes the subscription so no further dispatch invokes it.
    ///
    /// Running handlers are unaffected; they keep their lease until they
    /// complete, which is what a drain waits for.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.lease.retire();
    }

    fn lease(&self) -> Option<HandlerLease> {
        self.lease.try_acquire().then(|| HandlerLease {
            state: Arc::clone(&self.lease),
        })
    }
}

/// A lease that protects one running handler invocation.
///
/// The lease is acquired before a handler is invoked and released when its
/// future completes, fails or is dropped. [`EventSubscription::closed`]
/// resolves only when every lease is released, so a handler that never
/// completes is never reported as cleaned up.
#[derive(Debug)]
pub(crate) struct HandlerLease {
    state: Arc<LeaseState>,
}

impl Drop for HandlerLease {
    fn drop(&mut self) {
        self.state.release();
    }
}

/// A failure-free count of the registry contents for diagnostics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventDiagnostics {
    subscriptions: usize,
    published: usize,
    draining: usize,
    active_handlers: usize,
    last_error: Option<KernelError>,
}

impl EventDiagnostics {
    /// Returns the number of stored subscriptions, published or not.
    pub const fn subscriptions(&self) -> usize {
        self.subscriptions
    }

    /// Returns the number of published subscriptions that receive events.
    pub const fn published(&self) -> usize {
        self.published
    }

    /// Returns the number of closed subscriptions still waiting for handlers.
    pub const fn draining(&self) -> usize {
        self.draining
    }

    /// Returns the number of handler invocations currently running.
    pub const fn active_handlers(&self) -> usize {
        self.active_handlers
    }

    /// Returns the most recent handler failure, if any.
    pub const fn last_error(&self) -> Option<&KernelError> {
        self.last_error.as_ref()
    }
}

/// The registry of event subscriptions.
///
/// The registry takes only short locks: a dispatch snapshots the matching
/// subscriptions under a read lock, releases it, and then awaits handlers one
/// at a time. No handler, waker or user callback runs while a registry, scope
/// or commit lock is held.
pub(crate) struct EventRegistry {
    next_sequence: AtomicU64,
    subscriptions: RwLock<BTreeMap<EventTypeId, Vec<Arc<EventRegistration>>>>,
    all: RwLock<BTreeMap<SubscriptionId, Arc<EventRegistration>>>,
    hooked: Mutex<std::collections::BTreeSet<ScopeId>>,
    last_error: Mutex<Option<KernelError>>,
    shutdown: AtomicBool,
    unload_requests: Mutex<std::collections::BTreeSet<HandlerUnloadRequest>>,
}

impl EventRegistry {
    pub(crate) fn new() -> Self {
        Self {
            next_sequence: AtomicU64::new(1),
            subscriptions: RwLock::new(BTreeMap::new()),
            all: RwLock::new(BTreeMap::new()),
            hooked: Mutex::new(std::collections::BTreeSet::new()),
            last_error: Mutex::new(None),
            shutdown: AtomicBool::new(false),
            unload_requests: Mutex::new(std::collections::BTreeSet::new()),
        }
    }

    /// Registers a notify handler.
    #[expect(
        clippy::too_many_arguments,
        reason = "a subscription needs its key, target, owner identity, handler and visibility"
    )]
    pub(crate) fn subscribe_notify<T, F>(
        self: &Arc<Self>,
        key: EventKey<T>,
        scope: &Scope,
        target: SubscriptionScope,
        owner: Option<OwnerId>,
        generation: Option<Generation>,
        published: bool,
        liveness: HandlerLiveness,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> NotifyHandlerFuture + Send + Sync + 'static,
    {
        self.check_mode(&key, DispatchMode::Notify)?;
        let adapter = NotifyHandlerAdapter::<T, F> {
            handler: Arc::new(handler),
            marker: PhantomData,
        };
        self.register(
            key,
            scope,
            target,
            owner,
            generation,
            published,
            liveness,
            Box::new(adapter),
        )
    }

    /// Registers a transform handler.
    #[expect(
        clippy::too_many_arguments,
        reason = "a subscription needs its key, target, owner identity, handler and visibility"
    )]
    pub(crate) fn subscribe_transform<T, F>(
        self: &Arc<Self>,
        key: EventKey<T>,
        scope: &Scope,
        target: SubscriptionScope,
        owner: Option<OwnerId>,
        generation: Option<Generation>,
        published: bool,
        liveness: HandlerLiveness,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> TransformHandlerFuture<T>
            + Send
            + Sync
            + 'static,
    {
        self.check_mode(&key, DispatchMode::Transform)?;
        let adapter = TransformHandlerAdapter::<T, F> {
            handler: Arc::new(handler),
            marker: PhantomData,
        };
        self.register(
            key,
            scope,
            target,
            owner,
            generation,
            published,
            liveness,
            Box::new(adapter),
        )
    }

    /// Registers an intercept handler.
    #[expect(
        clippy::too_many_arguments,
        reason = "a subscription needs its key, target, owner identity, handler and visibility"
    )]
    pub(crate) fn subscribe_intercept<T, F>(
        self: &Arc<Self>,
        key: EventKey<T>,
        scope: &Scope,
        target: SubscriptionScope,
        owner: Option<OwnerId>,
        generation: Option<Generation>,
        published: bool,
        liveness: HandlerLiveness,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> InterceptHandlerFuture<T>
            + Send
            + Sync
            + 'static,
    {
        self.check_mode(&key, DispatchMode::Intercept)?;
        let adapter = InterceptHandlerAdapter::<T, F> {
            handler: Arc::new(handler),
            marker: PhantomData,
        };
        self.register(
            key,
            scope,
            target,
            owner,
            generation,
            published,
            liveness,
            Box::new(adapter),
        )
    }

    fn check_mode<T: Send + Sync + 'static>(
        &self,
        key: &EventKey<T>,
        actual: DispatchMode,
    ) -> Result<(), KernelError> {
        let expected = key.mode();
        if expected == actual {
            Ok(())
        } else {
            Err(KernelError::event_mode_mismatch(
                key.name(),
                expected,
                actual,
            ))
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "a registration needs its key, target, owner identity, handler and visibility"
    )]
    fn register<T: Send + Sync + 'static>(
        self: &Arc<Self>,
        key: EventKey<T>,
        scope: &Scope,
        target: SubscriptionScope,
        owner: Option<OwnerId>,
        generation: Option<Generation>,
        published: bool,
        liveness: HandlerLiveness,
        handler: Box<dyn ErasedHandler>,
    ) -> Result<EventSubscription, KernelError> {
        if self.shutdown.load(Ordering::Acquire) || scope.is_closed() {
            return Err(KernelError::scope_closed(scope.id()));
        }
        if target.anchor() != scope.id() {
            return Err(KernelError::internal_state(
                "an event subscription was anchored at a scope it does not own",
            ));
        }

        let sequence = self.next_sequence.fetch_add(1, Ordering::AcqRel);
        let registration = Arc::new(EventRegistration {
            id: SubscriptionId::allocate(),
            event: key.event_type(),
            mode: key.mode(),
            scope: target,
            owner,
            generation,
            sequence,
            handler,
            liveness,
            lease: Arc::new(LeaseState::new()),
            published: AtomicBool::new(published),
            closed: AtomicBool::new(false),
        });

        {
            let mut all = write_lock(&self.all);
            all.retain(|_, registration| {
                !registration.is_closed() || registration.active_handler_count() > 0
            });
            all.insert(registration.id, Arc::clone(&registration));
        }
        {
            let mut subscriptions = write_lock(&self.subscriptions);
            subscriptions
                .entry(registration.event.clone())
                .or_default()
                .push(Arc::clone(&registration));
        }
        self.install_close_hook(scope);

        let owner = Arc::new(SubscriptionOwner {
            registry: Arc::clone(self),
            registration: Arc::clone(&registration),
        });
        Ok(EventSubscription {
            registry: Arc::clone(self),
            registration,
            owner,
        })
    }

    fn install_close_hook(self: &Arc<Self>, scope: &Scope) {
        let installed = {
            let mut hooked = mutex_lock(&self.hooked);
            hooked.insert(scope.id())
        };
        if !installed {
            return;
        }
        let registry = Arc::clone(self);
        scope.add_close_hook(move |closed| registry.close_scope_subscriptions(closed));
    }

    /// Publishes a staged subscription so dispatches can see it.
    pub(crate) fn publish(&self, subscription: &EventSubscription) {
        subscription.registration.publish();
    }

    /// Closes one subscription so it receives no further event.
    ///
    /// The dispatch map entry is removed immediately. The diagnostic entry is
    /// kept while a handler still runs, so [`EventDiagnostics::draining`]
    /// reports it, and is pruned once the handler releases its lease.
    pub(crate) fn close(&self, registration: &Arc<EventRegistration>) {
        registration.close();
        {
            let mut subscriptions = write_lock(&self.subscriptions);
            if let Some(entries) = subscriptions.get_mut(&registration.event) {
                entries.retain(|entry| entry.id != registration.id);
                if entries.is_empty() {
                    let _removed = subscriptions.remove(&registration.event);
                }
            }
        }
        self.prune();
    }

    /// Removes closed subscriptions that no longer have a running handler.
    fn prune(&self) {
        let mut all = write_lock(&self.all);
        all.retain(|_, registration| {
            !registration.is_closed() || registration.active_handler_count() > 0
        });
    }

    /// Closes every subscription anchored at `scope`.
    ///
    /// This runs from the scope close hook, which the scope invokes after it is
    /// closed and outside its locks.
    pub(crate) fn close_scope_subscriptions(&self, scope: ScopeId) {
        let registrations = read_lock(&self.all).values().cloned().collect::<Vec<_>>();
        for registration in registrations {
            if registration.scope.anchor() == scope {
                self.close(&registration);
            }
        }
        let _removed = mutex_lock(&self.hooked).remove(&scope);
    }

    /// Returns every stored registration, including a closed subscription
    /// whose handler still runs.
    ///
    /// The caller receives shared registration handles only for the duration
    /// of a diagnostics read; a handler is never invoked and a payload is
    /// never read.
    pub(crate) fn registrations(&self) -> Vec<Arc<EventRegistration>> {
        read_lock(&self.all).values().cloned().collect()
    }

    /// Returns a snapshot of the registry counters.
    ///
    /// `subscriptions` counts the live subscriptions, `draining` counts the
    /// closed subscriptions whose handler is still running, and
    /// `active_handlers` counts the invocations that have not completed yet.
    /// Payloads are never recorded.
    pub(crate) fn diagnostics(&self) -> EventDiagnostics {
        let all = read_lock(&self.all);
        let mut diagnostics = EventDiagnostics::default();
        for registration in all.values() {
            let active = registration.active_handler_count();
            diagnostics.active_handlers += active;
            if registration.is_closed() {
                if active > 0 {
                    diagnostics.draining += 1;
                }
                continue;
            }
            diagnostics.subscriptions += 1;
            if registration.is_published() {
                diagnostics.published += 1;
            }
        }
        diagnostics.last_error = mutex_lock(&self.last_error).clone();
        diagnostics
    }

    fn record_error(&self, error: &KernelError) {
        *mutex_lock(&self.last_error) = Some(error.clone());
    }

    /// Stops accepting new subscriptions and dispatches.
    pub(crate) fn begin_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    /// Takes every deferred owner-unload request queued by a handler.
    pub(crate) fn take_unload_requests(&self) -> Vec<HandlerUnloadRequest> {
        std::mem::take(&mut *mutex_lock(&self.unload_requests))
            .into_iter()
            .collect()
    }

    /// Dispatches one event and awaits every matching handler in order.
    pub(crate) async fn dispatch<T: Send + Sync + 'static>(
        self: &Arc<Self>,
        key: EventKey<T>,
        emitter: Emitter,
        payload: Arc<T>,
        parent: Option<&EventTrace>,
        cancellation: Option<Cancellation>,
    ) -> Result<EventReport<T>, KernelError> {
        let spec = key.spec();
        if let Some(parent) = parent {
            if spec.reentrancy == ReentrancyPolicy::RejectSameEvent && parent.contains(&key) {
                return Err(KernelError::event_reentrancy_limit(
                    key.name(),
                    parent.path().iter().map(|node| node.name.clone()).collect(),
                    parent.depth() + 1,
                ));
            }
            if parent.depth() + 1 > spec.max_depth {
                return Err(KernelError::event_reentrancy_limit(
                    key.name(),
                    parent.path().iter().map(|node| node.name.clone()).collect(),
                    parent.depth() + 1,
                ));
            }
        }
        if self.shutdown.load(Ordering::Acquire) || emitter.scope.is_closed() {
            return Err(KernelError::scope_closed(emitter.scope.id()));
        }

        let event_id = EventId::allocate();
        let sequence = self.next_sequence.fetch_add(1, Ordering::AcqRel);
        let event = key.event_type();
        let trace = match parent {
            Some(parent) => parent.child_of(event_id, event.name.clone(), event.type_id),
            None => EventTrace::root_of(event_id, event.name.clone(), event.type_id),
        };

        let registrations = {
            let subscriptions = read_lock(&self.subscriptions);
            match subscriptions.get(&event) {
                Some(entries) => entries
                    .iter()
                    .filter(|entry| entry.is_dispatchable() && entry.scope.matches(&emitter.scope))
                    .cloned()
                    .collect::<Vec<_>>(),
                None => Vec::new(),
            }
        };

        let mut report = DispatchState {
            payload,
            invoked: 0,
            failures: Vec::new(),
            stopped: false,
        };

        let scope_id = emitter.scope.id();

        for registration in registrations {
            if let Some(cancellation) = &cancellation {
                if cancellation.is_cancelled() {
                    return Err(KernelError::event_dispatch_cancelled(
                        key.name(),
                        report.invoked,
                    ));
                }
            }
            let lease = match registration.lease() {
                Some(lease) => lease,
                None => continue,
            };

            let current = erase(Arc::clone(&report.payload));
            let envelope = ErasedEnvelope {
                event_id,
                event: event.clone(),
                spec,
                payload: current,
                scope_id,
                owner: emitter.owner,
                generation: emitter.generation,
                sequence,
                trace: trace.clone(),
            };
            let meta = EventMeta {
                event_id,
                name: event.name.clone(),
                scope_id,
                owner: emitter.owner,
                generation: emitter.generation,
                sequence,
                trace: trace.clone(),
                scope: emitter.scope.clone(),
            };

            let context =
                self.handler_context(meta, registration.liveness.clone(), cancellation.clone());
            let outcome = match catch_sync(|| registration.handler.invoke(envelope, context)) {
                Ok(future) => match CatchUnwind::new(future).await {
                    Ok(outcome) => outcome,
                    Err(_payload) => Err(KernelError::event_handler_panicked(
                        event.name.clone(),
                        registration.sequence,
                    )),
                },
                Err(_payload) => Err(KernelError::event_handler_panicked(
                    event.name.clone(),
                    registration.sequence,
                )),
            };
            drop(lease);

            match outcome {
                Ok(step) => {
                    report.invoked += 1;
                    report.payload = match Arc::clone(&step.payload).downcast::<T>() {
                        Ok(payload) => payload,
                        Err(_) => {
                            return Err(KernelError::internal_state(
                                "an event handler returned a payload of another type",
                            ));
                        }
                    };
                    if step.stop {
                        report.stopped = true;
                        break;
                    }
                }
                Err(error) => {
                    report.invoked += 1;
                    self.record_error(&error);
                    match spec.mode {
                        DispatchMode::Notify => {
                            report.failures.push(error);
                            if spec.observer_error == ObserverErrorPolicy::FailFast {
                                break;
                            }
                        }
                        DispatchMode::Transform | DispatchMode::Intercept => {
                            return Err(match error.code() {
                                crate::KernelErrorCode::EventHandlerPanicked => error,
                                _ => KernelError::event_handler_failed(
                                    key.name(),
                                    registration.sequence,
                                    error,
                                ),
                            });
                        }
                    }
                }
            }
        }

        Ok(EventReport {
            key,
            event_id,
            scope_id,
            invoked: report.invoked,
            failures: report.failures,
            payload: report.payload,
            stopped: report.stopped,
        })
    }

    fn handler_context(
        self: &Arc<Self>,
        meta: EventMeta,
        liveness: HandlerLiveness,
        cancellation: Option<Cancellation>,
    ) -> EventHandlerContext {
        EventHandlerContext {
            meta,
            registry: Arc::clone(self),
            liveness,
            cancellation,
        }
    }
}

struct DispatchState<T: Send + Sync + 'static> {
    payload: Arc<T>,
    invoked: usize,
    failures: Vec<KernelError>,
    stopped: bool,
}

/// An RAII handle to one event subscription.
///
/// [`EventSubscription::close`] is synchronous and idempotent. Dropping the
/// handle closes it as well, so a subscription cannot outlive the value that
/// owns it. Handlers that were already invoked keep running; use
/// [`EventSubscription::closed`] to wait for them.
pub struct EventSubscription {
    registry: Arc<EventRegistry>,
    registration: Arc<EventRegistration>,
    owner: Arc<SubscriptionOwner>,
}

/// Closes a subscription when the last [`EventSubscription`] handle is dropped.
///
/// The kernel keeps an internal handle for every subscription an activation
/// owns, so a plugin that discards the handle it received does not silently
/// lose its subscription; the subscription closes when the activation retires
/// or when the last handle is dropped, whichever happens first.
struct SubscriptionOwner {
    registry: Arc<EventRegistry>,
    registration: Arc<EventRegistration>,
}

impl Drop for SubscriptionOwner {
    fn drop(&mut self) {
        self.registry.close(&self.registration);
    }
}

impl Clone for EventSubscription {
    fn clone(&self) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            registration: Arc::clone(&self.registration),
            owner: Arc::clone(&self.owner),
        }
    }
}

impl EventSubscription {
    /// Returns the subscription identity.
    pub fn id(&self) -> SubscriptionId {
        self.registration.id()
    }

    /// Returns the stable event name.
    pub fn event_name(&self) -> &str {
        self.registration.event_name()
    }

    /// Returns the dispatch mode of the subscription.
    pub fn mode(&self) -> DispatchMode {
        self.registration.mode()
    }

    /// Returns the scope the subscription receives events from.
    pub fn scope(&self) -> SubscriptionScope {
        self.registration.scope()
    }

    /// Returns the owning activation, if a plugin registered it.
    pub fn owner_id(&self) -> Option<OwnerId> {
        self.registration.owner()
    }

    /// Returns the owning generation, if a plugin registered it.
    pub fn generation(&self) -> Option<Generation> {
        self.registration.generation()
    }

    /// Returns the registration sequence that fixes dispatch order.
    pub fn sequence(&self) -> u64 {
        self.registration.sequence()
    }

    /// Returns whether the subscription was published to dispatches.
    pub fn is_published(&self) -> bool {
        self.registration.is_published()
    }

    /// Returns whether the subscription has been closed.
    pub fn is_closed(&self) -> bool {
        self.registration.is_closed()
    }

    /// Returns the number of handler invocations currently running.
    pub fn active_handler_count(&self) -> usize {
        self.registration.active_handler_count()
    }

    /// Publishes the subscription so dispatches can see it.
    ///
    /// The kernel calls this when an activation commits. A subscription that
    /// is never published receives no events and is still revoked with its
    /// effect group.
    pub fn publish(&self) {
        self.registry.publish(self);
    }

    /// Closes the subscription. Idempotent.
    pub fn close(&self) {
        self.registry.close(&self.registration);
    }

    /// Waits until this subscription is closed and no handler is running.
    ///
    /// The future completes immediately for an already closed and idle
    /// subscription. It never claims cleanup while a handler is still running.
    pub async fn closed(&self) {
        let registration = Arc::clone(&self.registration);
        registration.close();
        registration.lease.wait().await;
    }

    pub(crate) fn registration(&self) -> &Arc<EventRegistration> {
        &self.registration
    }
}

impl fmt::Debug for EventSubscription {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventSubscription")
            .field("id", &self.id())
            .field("event", &self.event_name())
            .field("mode", &self.mode())
            .field("scope", &self.scope())
            .field("owner", &self.owner_id())
            .field("generation", &self.generation())
            .field("sequence", &self.sequence())
            .field("published", &self.is_published())
            .field("closed", &self.is_closed())
            .field("active_handlers", &self.active_handler_count())
            .finish()
    }
}

fn erase<T: Send + Sync + 'static>(payload: Arc<T>) -> ErasedPayload {
    payload
}

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    match lock.read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    match lock.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn mutex_lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
