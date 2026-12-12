//! The unified, read-only kernel diagnostics snapshot.
//!
//! [`Kernel::snapshot`](crate::Kernel::snapshot) returns a [`KernelSnapshot`]:
//! one value object that describes the scope tree, the services registered in
//! it, every plugin record with its current generation and pending operation,
//! every revoked effect group that still waits for a drain, the event registry
//! and the shutdown phase. A caller no longer has to combine
//! [`Kernel::pending_operations`](crate::Kernel::pending_operations),
//! [`Kernel::plugin_handle`](crate::Kernel::plugin_handle),
//! [`Kernel::event_diagnostics`](crate::Kernel::event_diagnostics) and a scope
//! walk to explain why a plugin is stuck.
//!
//! # Consistency
//!
//! Plugin records, pending operations and pending drains are captured while
//! the kernel's commit lock is held, in the same order the kernel itself uses
//! for state changes (`commit -> plugins -> shutdown -> pending_drains`). A
//! record therefore contributes exactly one generation to a snapshot: the
//! current activation is reported under [`PluginSnapshot::current`] and the
//! not yet published operation under [`PluginSnapshot::operation`], never a
//! mixture of two generations in one field.
//!
//! The scope registry and the event registry are read through their own short
//! locks. A host that mutates a [`Scope`](crate::Scope) directly bypasses the
//! kernel commit boundary; [`KernelSnapshot::revision`] is read at the start of
//! the capture, so the scope and service rows describe the tree as it was
//! observed at that revision or later.
//!
//! # Safety
//!
//! The snapshot owns every value it reports. It holds no registry, commit or
//! scope lock, no [`Arc`](std::sync::Arc) to a plugin record or effect group,
//! and no plugin, Lua or payload reference. It can be printed, stored or sent
//! to another thread after the kernel has continued mounting, reloading and
//! unloading. It never contains a service value, an event payload or a panic
//! payload: only names, types, identities, phases and structured errors are
//! reported.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::dependency::{OperationKind, PendingDependency, PendingReason};
use crate::effect::EffectGroupState;
use crate::error::{KernelError, KernelErrorCode};
use crate::event::{
    DispatchMode, EventDiagnostics, EventRegistration, EventRegistry, SubscriptionScope,
};
use crate::id::{
    Generation, KernelName, OperationId, OwnerId, PluginId, ScopeId, ServiceId, SubscriptionId,
};
use crate::kernel::{
    CurrentActivation, KernelInner, OperationSlot, PendingDrain,
    PendingDrainOrigin as KernelPendingDrainOrigin, PluginKey, PluginRecord, ShutdownPhase,
};
use crate::lifecycle::PluginState;
use crate::plugin::{
    PluginDescriptor, PluginVersion, ProviderReplacePolicy, ProviderUnavailablePolicy,
    ServiceDeclaration,
};
use crate::scope::{Scope, ScopeVisibility};
use crate::service::ServiceEntry;

/// One consistent, read-only view of a kernel.
///
/// Build it with [`Kernel::snapshot`](crate::Kernel::snapshot). Every field is
/// an owned value, so the snapshot stays valid while the kernel continues to
/// change.
#[derive(Debug)]
pub struct KernelSnapshot {
    root_scope: ScopeId,
    revision: u64,
    scopes: Vec<ScopeSnapshot>,
    plugins: Vec<PluginSnapshot>,
    pending_drains: Vec<PendingDrainSnapshot>,
    events: EventSnapshot,
    shutdown: ShutdownSnapshot,
}

impl KernelSnapshot {
    /// Captures one snapshot of `inner`.
    ///
    /// The capture holds the commit lock so no plugin record can change while
    /// it is read. It never runs plugin code, an event handler or an effect
    /// cleanup.
    pub(crate) fn capture(inner: &KernelInner) -> Self {
        let root = inner.scope();
        let revision = root.revision();
        let commit = inner.commit_guard();
        let records = inner.plugins_guard();
        let mut scopes = capture_scopes(root);
        let private_scopes = records
            .values()
            .filter_map(PluginRecord::private_scope_id)
            .collect::<BTreeSet<_>>();
        for scope in &mut scopes {
            scope.activation_private = private_scopes.contains(&scope.id);
        }
        let plugins = capture_plugins(inner, &records, revision);
        let shutdown = ShutdownSnapshot::capture(inner);
        let pending_drains = inner
            .pending_drains_guard()
            .iter()
            .map(PendingDrainSnapshot::capture)
            .collect();
        drop(records);
        drop(commit);
        let events = EventSnapshot::capture(inner.events());
        Self {
            root_scope: root.id(),
            revision,
            scopes,
            plugins,
            pending_drains,
            events,
            shutdown,
        }
    }

    /// Returns the kernel's root provider scope.
    pub const fn root_scope(&self) -> ScopeId {
        self.root_scope
    }

    /// Returns the scope-tree revision observed when the capture started.
    ///
    /// A revision that is equal before and after two snapshots means no
    /// service, replacement, removal or scope closure was committed through
    /// the tree in between.
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns every live scope in the tree, root first.
    ///
    /// The list includes the activation-private child scope of each current
    /// activation; [`ScopeSnapshot::is_activation_private`] distinguishes it
    /// from a provider scope. The root is included even after it closed, so a
    /// snapshot taken after shutdown still reports its closed state.
    pub fn scopes(&self) -> &[ScopeSnapshot] {
        &self.scopes
    }

    /// Returns one scope row by identity.
    pub fn scope(&self, scope: ScopeId) -> Option<&ScopeSnapshot> {
        self.scopes.iter().find(|entry| entry.id == scope)
    }

    /// Returns every plugin record, ordered by scope and plugin identity.
    pub fn plugins(&self) -> &[PluginSnapshot] {
        &self.plugins
    }

    /// Returns one plugin row by target provider scope and identity.
    pub fn plugin(&self, scope: ScopeId, plugin: &PluginId) -> Option<&PluginSnapshot> {
        self.plugins
            .iter()
            .find(|entry| entry.scope_id == scope && &entry.plugin == plugin)
    }

    /// Returns every revoked effect group that still waits for a drain.
    ///
    /// An entry appears after a cancelled or abandoned drain, or after a
    /// synchronous scope close could not await its cleanups. It disappears
    /// when [`Kernel::drain_pending`](crate::Kernel::drain_pending) finishes
    /// the group.
    pub fn pending_drains(&self) -> &[PendingDrainSnapshot] {
        &self.pending_drains
    }

    /// Returns the event registry summary.
    pub const fn events(&self) -> &EventSnapshot {
        &self.events
    }

    /// Returns the shutdown summary.
    pub const fn shutdown(&self) -> &ShutdownSnapshot {
        &self.shutdown
    }
}

impl fmt::Display for KernelSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let services = self
            .scopes
            .iter()
            .map(|scope| scope.services.len())
            .sum::<usize>();
        let diagnostics = self.events.diagnostics();
        write!(
            formatter,
            "kernel snapshot root={} revision={} scopes={} services={} plugins={} pending-drains={} subscriptions={} active-handlers={} shutdown={}",
            self.root_scope,
            self.revision,
            self.scopes.len(),
            services,
            self.plugins.len(),
            self.pending_drains.len(),
            diagnostics.published(),
            diagnostics.active_handlers(),
            self.shutdown.stage.as_str(),
        )
    }
}

/// One scope of the kernel tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeSnapshot {
    id: ScopeId,
    parent: Option<ScopeId>,
    children: Vec<ScopeId>,
    visibility: ScopeVisibility,
    closed: bool,
    activation_private: bool,
    services: Vec<ServiceSnapshot>,
}

impl ScopeSnapshot {
    /// Returns the scope identity.
    pub const fn id(&self) -> ScopeId {
        self.id
    }

    /// Returns the parent scope identity, or `None` for the root.
    pub const fn parent(&self) -> Option<ScopeId> {
        self.parent
    }

    /// Returns the live child scopes, ordered by identity.
    pub fn children(&self) -> &[ScopeId] {
        &self.children
    }

    /// Returns the visibility rule the scope was created with.
    pub const fn visibility(&self) -> ScopeVisibility {
        self.visibility
    }

    /// Returns whether the scope has been closed.
    ///
    /// Only the root can be reported closed: closed child scopes are removed
    /// from the tree index and are no longer part of a snapshot.
    pub const fn closed(&self) -> bool {
        self.closed
    }

    /// Returns whether this scope is the private child scope of one activation.
    ///
    /// A private scope holds the activation's `register_private` services and
    /// is not a provider scope. Hosts normally deploy plugins into the root or
    /// into an application scope they created.
    pub const fn is_activation_private(&self) -> bool {
        self.activation_private
    }

    /// Returns the services registered directly in this scope.
    ///
    /// Inherited and bridged services are not copied into a child's row; they
    /// remain reported on the scope that owns the registration.
    pub fn services(&self) -> &[ServiceSnapshot] {
        &self.services
    }
}

/// One service registration owned by a scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceSnapshot {
    service: ServiceId,
    name: KernelName,
    type_name: &'static str,
    owner_scope: ScopeId,
    owner: OwnerId,
    generation: Generation,
    active_leases: usize,
    retired: bool,
}

impl ServiceSnapshot {
    /// Returns the registration identity.
    pub const fn service(&self) -> ServiceId {
        self.service
    }

    /// Returns the stable service name.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Returns the Rust type name recorded for the value.
    pub const fn type_name(&self) -> &'static str {
        self.type_name
    }

    /// Returns the scope that owns the registration.
    pub const fn owner_scope(&self) -> ScopeId {
        self.owner_scope
    }

    /// Returns the activation that made the registration.
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// Returns the generation of the registration.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the number of active [`ServiceLease`](crate::ServiceLease)s.
    ///
    /// A drain for the owning effect group waits until this count reaches
    /// zero. A non-zero count therefore explains a blocked drain even though
    /// the registration itself is no longer resolvable.
    pub const fn active_leases(&self) -> usize {
        self.active_leases
    }

    /// Returns whether the registration has been retired.
    ///
    /// A retired entry is no longer resolvable and is normally already absent
    /// from the owning registry; the flag is reported so a snapshot never
    /// presents a retired registration as visible.
    pub const fn retired(&self) -> bool {
        self.retired
    }
}

/// One required service declaration and its current availability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequirementSnapshot {
    declaration: ServiceDeclaration,
    status: RequirementStatus,
}

impl RequirementSnapshot {
    /// Returns the required declaration.
    pub fn declaration(&self) -> &ServiceDeclaration {
        &self.declaration
    }

    /// Returns the availability of the declaration for the plugin's provider
    /// scope.
    pub const fn status(&self) -> &RequirementStatus {
        &self.status
    }
}

/// The availability of one required service declaration.
///
/// The variants separate the three situations a caller must not confuse: the
/// service was never registered ([`RequirementStatus::Missing`] with
/// [`PendingReason::ProviderNotMounted`]), it exists but another scope owns it
/// ([`RequirementStatus::OutsideScope`]), and a provider existed before but was
/// revoked ([`RequirementStatus::Missing`] with
/// [`PendingReason::ProviderRevoked`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequirementStatus {
    /// A visible service satisfies the declaration.
    Available {
        /// The identity of the visible registration.
        service: ServiceId,
        /// The scope that owns the registration.
        scope: ScopeId,
        /// The activation that made the registration; host registrations
        /// allocate their own owner.
        owner: OwnerId,
        /// The generation of the visible registration.
        generation: Generation,
    },
    /// No visible provider exists; `reason` classifies why.
    Missing {
        /// Why no provider is available.
        reason: PendingReason,
    },
    /// A provider with this name exists in the tree but is hidden from the
    /// plugin's scope by scope isolation.
    OutsideScope {
        /// A scope that owns the hidden registration.
        registered_in: ScopeId,
    },
    /// A visible registration exists with another Rust type.
    TypeMismatch {
        /// The Rust type name recorded by the visible registration.
        registered_type: &'static str,
    },
    /// The provider scope is closed, so nothing can be resolved from it.
    ScopeClosed,
    /// The kernel could not classify the resolution failure by its stable
    /// error code. This is an internal diagnostic, not a normal lifecycle
    /// state.
    Unavailable {
        /// The stable classification of the failure.
        code: KernelErrorCode,
    },
}

/// One plugin record with its current generation and pending operation.
///
/// The record is identified by its target provider scope and plugin identity,
/// because the same plugin may be deployed independently in sibling scopes.
#[derive(Debug)]
pub struct PluginSnapshot {
    scope_id: ScopeId,
    plugin: PluginId,
    version: PluginVersion,
    state: PluginState,
    replace_policy: ProviderReplacePolicy,
    unavailable_policy: ProviderUnavailablePolicy,
    current: Option<CurrentGenerationSnapshot>,
    operation: Option<OperationSnapshot>,
    requirements: Vec<RequirementSnapshot>,
    blocked_on: Option<PluginBlockReason>,
}

impl PluginSnapshot {
    /// Returns the target provider scope.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the plugin identity.
    pub fn plugin(&self) -> PluginId {
        self.plugin.clone()
    }

    /// Returns the committed descriptor version.
    ///
    /// For a pending reload this is the version that is still serving; the
    /// version of the candidate generation is reported by
    /// [`OperationSnapshot::version`]. A pending mount has no current
    /// generation, so this is the version it will publish.
    pub fn version(&self) -> PluginVersion {
        self.version.clone()
    }

    /// Returns the current lifecycle state of the record.
    ///
    /// Like [`PluginHandle::state`](crate::PluginHandle::state), a record with
    /// a serving generation reports `ACTIVE` while a reload or restart
    /// candidate is still loading. The candidate state is reported by
    /// [`OperationSnapshot::state`].
    pub const fn state(&self) -> PluginState {
        self.state
    }

    /// Returns what the recorder does when a required provider is replaced.
    pub const fn replace_policy(&self) -> ProviderReplacePolicy {
        self.replace_policy
    }

    /// Returns what the recorder does when a required provider disappears.
    pub const fn unavailable_policy(&self) -> ProviderUnavailablePolicy {
        self.unavailable_policy
    }

    /// Returns the current activation, if one is serving.
    ///
    /// A pending mount has no current activation. A record that is
    /// `UNLOADING` has already taken its activation out of the record so that
    /// the drain owns it; that state is reported through
    /// [`PluginSnapshot::blocked_on`].
    pub const fn current(&self) -> Option<&CurrentGenerationSnapshot> {
        self.current.as_ref()
    }

    /// Returns the operation that has not published yet, if any.
    pub const fn operation(&self) -> Option<&OperationSnapshot> {
        self.operation.as_ref()
    }

    /// Returns every required declaration of the evaluated descriptor and its
    /// availability.
    ///
    /// The evaluated descriptor is the pending operation's descriptor when one
    /// exists and the committed descriptor otherwise, so the rows always
    /// explain the dependency state the kernel is currently enforcing.
    pub fn requirements(&self) -> &[RequirementSnapshot] {
        &self.requirements
    }

    /// Returns why the record has not reached a settled state, if it has not.
    ///
    /// `None` means an active generation is serving with no pending operation,
    /// or a failed record has no retry.
    pub const fn blocked_on(&self) -> Option<&PluginBlockReason> {
        self.blocked_on.as_ref()
    }
}

/// The current generation of one plugin activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurrentGenerationSnapshot {
    generation: Generation,
    owner: OwnerId,
    effect_state: EffectGroupState,
    active_leases: usize,
}

impl CurrentGenerationSnapshot {
    /// Returns the current activation generation.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the activation owner recorded on its registrations.
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// Returns the state of the activation's effect group.
    pub const fn effect_state(&self) -> EffectGroupState {
        self.effect_state
    }

    /// Returns the number of service and handler leases still protecting the
    /// activation's registrations.
    pub const fn active_leases(&self) -> usize {
        self.active_leases
    }
}

/// One operation that has not published its generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperationSnapshot {
    operation: OperationId,
    kind: OperationKind,
    generation: Generation,
    state: PluginState,
    version: PluginVersion,
    missing: Vec<PendingDependency>,
    revision: u64,
}

impl OperationSnapshot {
    /// Returns the operation identity.
    pub const fn operation(&self) -> OperationId {
        self.operation
    }

    /// Returns the lifecycle operation the record is performing.
    pub const fn kind(&self) -> OperationKind {
        self.kind
    }

    /// Returns the generation the operation will publish.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the operation state: `PENDING` or `LOADING`.
    pub const fn state(&self) -> PluginState {
        self.state
    }

    /// Returns the candidate descriptor version.
    pub fn version(&self) -> PluginVersion {
        self.version.clone()
    }

    /// Returns every required declaration that is still missing.
    pub fn missing(&self) -> &[PendingDependency] {
        &self.missing
    }

    /// Returns the scope-tree revision the snapshot was taken at.
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

/// Why a plugin record has not reached a settled state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginBlockReason {
    /// The pending operation still misses at least one required service.
    MissingServices {
        /// The operation that is waiting.
        operation: OperationId,
        /// The number of missing required declarations.
        missing: usize,
    },
    /// The operation is loading or waiting to publish a new generation.
    ///
    /// This is the state of a reload or restart that already resolved every
    /// required service; the previous generation keeps serving until the new
    /// one commits.
    WaitingForGeneration {
        /// The operation that is loading.
        operation: OperationId,
        /// The generation the operation will publish.
        generation: Generation,
    },
    /// The record is unloading and its effect drain has not completed.
    ///
    /// The remaining cleanup is either awaited by the caller that started the
    /// unload or recorded in [`KernelSnapshot::pending_drains`] after a
    /// cancellation. A pending entry reports the active lease count.
    EffectDrain,
}

/// Why a revoked effect group is still waiting for its drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingDrainOrigin {
    /// The drain was cancelled, or the future that drove it was dropped.
    Cancelled,
    /// A synchronous scope close revoked the activation and could not await.
    ScopeClosed,
}

impl PendingDrainOrigin {
    /// Returns the stable lowercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::ScopeClosed => "scope-closed",
        }
    }
}

impl fmt::Display for PendingDrainOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One revoked effect group that still waits for its drain.
#[derive(Clone, Debug)]
pub struct PendingDrainSnapshot {
    scope_id: ScopeId,
    plugin: PluginId,
    generation: Generation,
    owner: OwnerId,
    origin: PendingDrainOrigin,
    effect_state: EffectGroupState,
    pending_cleanups: usize,
    active_leases: usize,
    failures: Vec<KernelError>,
}

impl PendingDrainSnapshot {
    /// Returns the provider scope the activation targeted.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the plugin that owns the revoked group.
    pub fn plugin(&self) -> PluginId {
        self.plugin.clone()
    }

    /// Returns the generation that owned the revoked group.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the activation owner of the revoked group.
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// Returns why the group is still pending.
    pub const fn origin(&self) -> PendingDrainOrigin {
        self.origin
    }

    /// Returns whether the drain was cancelled or abandoned.
    ///
    /// A scope-close drain is pending because a synchronous close cannot await,
    /// not because anyone cancelled it.
    pub const fn cancelled(&self) -> bool {
        matches!(self.origin, PendingDrainOrigin::Cancelled)
    }

    /// Returns the state of the revoked effect group.
    pub const fn effect_state(&self) -> EffectGroupState {
        self.effect_state
    }

    /// Returns the number of cleanups that have not run yet, including a
    /// cleanup that is currently in flight.
    pub const fn pending_cleanups(&self) -> usize {
        self.pending_cleanups
    }

    /// Returns the number of leases still protecting the group's
    /// registrations.
    ///
    /// A non-zero count is the direct explanation for a blocked drain.
    pub const fn active_leases(&self) -> usize {
        self.active_leases
    }

    /// Returns the cleanup failures already collected for the group.
    pub fn failures(&self) -> &[KernelError] {
        &self.failures
    }
}

/// The shutdown state of the kernel.
#[derive(Clone, Debug)]
pub struct ShutdownSnapshot {
    stage: ShutdownStage,
    accepting_operations: bool,
    waiting_callers: usize,
    resumable: bool,
    dropped_without_shutdown: bool,
    skipped_drains: Vec<KernelError>,
}

impl ShutdownSnapshot {
    /// Returns the current stage.
    pub const fn stage(&self) -> ShutdownStage {
        self.stage
    }

    /// Returns whether the kernel still accepts new mounts, subscriptions and
    /// emits.
    ///
    /// This becomes `false` as soon as a shutdown begins, including a
    /// cancelled one. A pending operation that cannot publish after shutdown
    /// started is explained here rather than by a plugin record.
    pub const fn accepting_operations(&self) -> bool {
        self.accepting_operations
    }

    /// Returns the number of callers waiting for another caller to finish
    /// shutdown.
    ///
    /// A non-zero count means a concurrent [`Kernel::shutdown`](crate::Kernel::shutdown)
    /// is blocked on the driver rather than finished.
    pub const fn waiting_callers(&self) -> usize {
        self.waiting_callers
    }

    /// Returns whether a cancelled shutdown still owns activations that a
    /// later shutdown resumes.
    ///
    /// A cancelled shutdown moves its revoked activations out of the plugin
    /// records into the resumable shutdown work, so those records no longer
    /// appear in this snapshot while the kernel still rejects new operations.
    /// [`Kernel::shutdown`](crate::Kernel::shutdown) or
    /// [`Kernel::shutdown_with_cancellation`](crate::Kernel::shutdown_with_cancellation)
    /// resumes that work.
    pub const fn resumable(&self) -> bool {
        self.resumable
    }

    /// Returns whether the last kernel handle was dropped without a completed
    /// shutdown.
    ///
    /// This mirrors [`Kernel::diagnostics`](crate::Kernel::diagnostics); a
    /// live kernel reports `false`.
    pub const fn dropped_without_shutdown(&self) -> bool {
        self.dropped_without_shutdown
    }

    /// Returns the drop-time `DRAIN_SKIPPED` diagnostics.
    ///
    /// This mirrors [`Kernel::diagnostics`](crate::Kernel::diagnostics); a
    /// live kernel reports an empty vector.
    pub fn skipped_drains(&self) -> &[KernelError] {
        &self.skipped_drains
    }
}

/// One phase of the kernel shutdown state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownStage {
    /// No shutdown has started.
    Idle,
    /// A caller is stopping, draining and closing the kernel.
    Running,
    /// Every activation drained and the provider scope closed.
    Complete,
}

impl ShutdownStage {
    /// Returns the stable uppercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Running => "RUNNING",
            Self::Complete => "COMPLETE",
        }
    }
}

impl fmt::Display for ShutdownStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The event registry summary and its live subscription rows.
#[derive(Clone, Debug)]
pub struct EventSnapshot {
    diagnostics: EventDiagnostics,
    subscriptions: Vec<EventSubscriptionSnapshot>,
}

impl EventSnapshot {
    /// Returns the registry counters and the most recent structured handler
    /// failure.
    pub const fn diagnostics(&self) -> &EventDiagnostics {
        &self.diagnostics
    }

    /// Returns every live subscription, ordered by registration sequence.
    pub fn subscriptions(&self) -> &[EventSubscriptionSnapshot] {
        &self.subscriptions
    }

    /// Returns the live subscriptions anchored at `anchor`.
    pub fn subscriptions_in(&self, anchor: ScopeId) -> Vec<&EventSubscriptionSnapshot> {
        self.subscriptions
            .iter()
            .filter(|subscription| subscription.scope.anchor() == anchor)
            .collect()
    }

    /// Returns the live subscriptions for one stable event name.
    pub fn subscriptions_for_event(&self, event: &str) -> Vec<&EventSubscriptionSnapshot> {
        self.subscriptions
            .iter()
            .filter(|subscription| subscription.event.as_str() == event)
            .collect()
    }
}

/// One live event subscription.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventSubscriptionSnapshot {
    subscription: SubscriptionId,
    event: KernelName,
    mode: DispatchMode,
    scope: SubscriptionScope,
    owner: Option<OwnerId>,
    generation: Option<Generation>,
    sequence: u64,
    published: bool,
    draining: bool,
    active_handlers: usize,
}

impl EventSubscriptionSnapshot {
    /// Returns the subscription identity.
    pub const fn subscription(&self) -> SubscriptionId {
        self.subscription
    }

    /// Returns the stable event name.
    pub fn event(&self) -> &KernelName {
        &self.event
    }

    /// Returns the dispatch mode.
    pub const fn mode(&self) -> DispatchMode {
        self.mode
    }

    /// Returns the scope the subscription receives events from.
    pub const fn scope(&self) -> SubscriptionScope {
        self.scope
    }

    /// Returns the owning activation, or `None` for a host subscription.
    pub const fn owner(&self) -> Option<OwnerId> {
        self.owner
    }

    /// Returns the owning generation, or `None` for a host subscription.
    pub const fn generation(&self) -> Option<Generation> {
        self.generation
    }

    /// Returns the registration sequence that fixes dispatch order.
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns whether the subscription is visible to dispatches.
    pub const fn published(&self) -> bool {
        self.published
    }

    /// Returns whether the subscription is closed while a handler still runs.
    pub const fn draining(&self) -> bool {
        self.draining
    }

    /// Returns the number of handler invocations currently running.
    pub const fn active_handlers(&self) -> usize {
        self.active_handlers
    }
}

fn capture_scopes(root: &Scope) -> Vec<ScopeSnapshot> {
    let mut scopes = vec![ScopeSnapshot::capture(root)];
    for scope in root.live_scopes() {
        if scope.id() != root.id() {
            scopes.push(ScopeSnapshot::capture(&scope));
        }
    }

    let mut children = BTreeMap::<ScopeId, Vec<ScopeId>>::new();
    for scope in &scopes {
        if let Some(parent) = scope.parent {
            children.entry(parent).or_default().push(scope.id);
        }
    }
    for scope in &mut scopes {
        if let Some(ids) = children.remove(&scope.id) {
            scope.children = ids;
        }
    }
    scopes
}

impl ScopeSnapshot {
    fn capture(scope: &Scope) -> Self {
        Self {
            id: scope.id(),
            parent: scope.parent_id(),
            children: Vec::new(),
            visibility: scope.visibility(),
            closed: scope.is_closed(),
            activation_private: false,
            services: scope
                .local_services()
                .iter()
                .map(|entry| ServiceSnapshot::capture(entry.as_ref()))
                .collect(),
        }
    }
}

impl ServiceSnapshot {
    fn capture(entry: &ServiceEntry) -> Self {
        Self {
            service: entry.id,
            name: entry.name.clone(),
            type_name: entry.type_name,
            owner_scope: entry.owner_id,
            owner: entry.owner_activation,
            generation: entry.generation,
            active_leases: entry.lease_state.active_count(),
            retired: entry.lease_state.is_retired(),
        }
    }
}

fn capture_plugins(
    inner: &KernelInner,
    records: &BTreeMap<PluginKey, PluginRecord>,
    revision: u64,
) -> Vec<PluginSnapshot> {
    let mut plugins = Vec::with_capacity(records.len());
    for record in records.values() {
        let descriptor = record.operation_descriptor();
        let provider = record.provider();
        let requirements = capture_requirements(inner, records, provider, descriptor);
        let current = record
            .current_activation()
            .map(CurrentGenerationSnapshot::capture);
        let operation = record
            .operation_slot()
            .map(|slot| OperationSnapshot::capture(slot, revision));
        plugins.push(PluginSnapshot {
            scope_id: record.scope_id(),
            plugin: descriptor.id(),
            version: record.descriptor().version(),
            state: record.record_state(),
            replace_policy: record.descriptor().provider_replace_policy(),
            unavailable_policy: record.descriptor().provider_unavailable_policy(),
            current,
            operation,
            requirements,
            blocked_on: block_reason(record),
        });
    }
    plugins
}

fn capture_requirements(
    inner: &KernelInner,
    records: &BTreeMap<PluginKey, PluginRecord>,
    provider: &Scope,
    descriptor: &PluginDescriptor,
) -> Vec<RequirementSnapshot> {
    let mut declarations = BTreeSet::new();
    declarations.extend(descriptor.requires().iter().cloned());
    declarations
        .into_iter()
        .map(|declaration| {
            let status = requirement_status(inner, records, provider, &declaration);
            RequirementSnapshot {
                declaration,
                status,
            }
        })
        .collect()
}

fn requirement_status(
    inner: &KernelInner,
    records: &BTreeMap<PluginKey, PluginRecord>,
    provider: &Scope,
    declaration: &ServiceDeclaration,
) -> RequirementStatus {
    match provider.resolve_declaration(
        declaration.name(),
        declaration.type_id(),
        declaration.type_name(),
        None,
    ) {
        Ok(entry) => RequirementStatus::Available {
            service: entry.id,
            scope: entry.owner_id,
            owner: entry.owner_activation,
            generation: entry.generation,
        },
        Err(KernelError::ServiceTypeMismatch { actual, .. }) => RequirementStatus::TypeMismatch {
            registered_type: actual,
        },
        Err(KernelError::ServiceOutsideScope { registered_in, .. }) => {
            RequirementStatus::OutsideScope { registered_in }
        }
        Err(KernelError::ScopeClosed { .. }) => RequirementStatus::ScopeClosed,
        Err(KernelError::ServiceNotFound { .. }) => RequirementStatus::Missing {
            reason: inner.pending_reason(records, provider, declaration),
        },
        Err(error) => RequirementStatus::Unavailable { code: error.code() },
    }
}

impl CurrentGenerationSnapshot {
    fn capture(current: &CurrentActivation) -> Self {
        Self {
            generation: current.generation(),
            owner: current.owner(),
            effect_state: current.effects().state(),
            active_leases: current.effects().pending_lease_count(),
        }
    }
}

impl OperationSnapshot {
    fn capture(slot: &OperationSlot, revision: u64) -> Self {
        Self {
            operation: slot.id(),
            kind: slot.kind(),
            generation: slot.generation(),
            state: slot.state(),
            version: slot.descriptor().version(),
            missing: slot.missing().to_vec(),
            revision,
        }
    }
}

fn block_reason(record: &PluginRecord) -> Option<PluginBlockReason> {
    if let Some(operation) = record.operation_slot() {
        if !operation.missing().is_empty() {
            return Some(PluginBlockReason::MissingServices {
                operation: operation.id(),
                missing: operation.missing().len(),
            });
        }
        return Some(PluginBlockReason::WaitingForGeneration {
            operation: operation.id(),
            generation: operation.generation(),
        });
    }
    if record.current_activation().is_none() && record.stored_state() == PluginState::Unloading {
        return Some(PluginBlockReason::EffectDrain);
    }
    None
}

impl PendingDrainSnapshot {
    fn capture(drain: &PendingDrain) -> Self {
        let effects = drain.effects();
        Self {
            scope_id: drain.scope_id(),
            plugin: drain.plugin().clone(),
            generation: drain.generation(),
            owner: effects.owner(),
            origin: match drain.origin() {
                KernelPendingDrainOrigin::Cancelled => PendingDrainOrigin::Cancelled,
                KernelPendingDrainOrigin::ScopeClosed => PendingDrainOrigin::ScopeClosed,
            },
            effect_state: effects.state(),
            pending_cleanups: effects.pending_cleanup_count(),
            active_leases: effects.pending_lease_count(),
            failures: drain.failures().to_vec(),
        }
    }
}

impl ShutdownSnapshot {
    fn capture(inner: &KernelInner) -> Self {
        let (phase, waiting_callers, resumable) = inner.shutdown_phase();
        Self {
            stage: match phase {
                ShutdownPhase::Idle => ShutdownStage::Idle,
                ShutdownPhase::Running => ShutdownStage::Running,
                ShutdownPhase::Complete => ShutdownStage::Complete,
            },
            accepting_operations: !inner.shutdown_started(),
            waiting_callers,
            resumable,
            dropped_without_shutdown: inner.dropped_without_shutdown(),
            skipped_drains: inner.skipped_drains(),
        }
    }
}

impl EventSnapshot {
    fn capture(registry: &EventRegistry) -> Self {
        let diagnostics = registry.diagnostics();
        let subscriptions = registry
            .registrations()
            .iter()
            .filter(|registration| {
                !registration.is_closed() || registration.active_handler_count() > 0
            })
            .map(|registration| EventSubscriptionSnapshot::capture(registration))
            .collect();
        Self {
            diagnostics,
            subscriptions,
        }
    }
}

impl EventSubscriptionSnapshot {
    fn capture(registration: &EventRegistration) -> Self {
        Self {
            subscription: registration.id(),
            event: registration.event().clone(),
            mode: registration.mode(),
            scope: registration.scope(),
            owner: registration.owner(),
            generation: registration.generation(),
            sequence: registration.sequence(),
            published: registration.is_published(),
            draining: registration.is_closed() && registration.active_handler_count() > 0,
            active_handlers: registration.active_handler_count(),
        }
    }
}
