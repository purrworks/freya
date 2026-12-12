//! Scope trees, visibility and the scoped typed service registry.

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};
use std::task::{Context as TaskContext, Poll, Waker};

use crate::error::KernelError;
use crate::id::{Generation, KernelName, OwnerId, ScopeId, ServiceId};
use crate::plugin::ServiceDeclaration;
use crate::service::{LeasedService, ServiceEntry, ServiceHandle, ServiceKey};
use crate::unwind::{catch_sync, PanicPayload};

type ServiceMap = BTreeMap<KernelName, Arc<ServiceEntry>>;
type BridgeMap = BTreeMap<KernelName, Arc<BridgeEntry>>;

/// The kind of one change to a scope tree's visible service set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ServiceChangeKind {
    /// A service became visible for the first time.
    Published,
    /// A visible service was replaced by a new registration.
    Replaced,
    /// A visible service was removed.
    Revoked,
    /// The scope that owned a service was closed.
    ScopeClosed,
}

impl ServiceChangeKind {
    /// Returns the stable lowercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Published => "published",
            Self::Replaced => "replaced",
            Self::Revoked => "revoked",
            Self::ScopeClosed => "scope-closed",
        }
    }
}

/// One change to the visible service set of a scope tree.
///
/// A change is emitted after the registry mutation has committed and after the
/// write lock has been released, so a listener that reacts to it may resolve
/// services immediately. The [`revision`](Self::revision) is monotonic per
/// scope tree and lets a waiter prove that it has not missed an update between
/// reading the dependency state and registering its waker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceChange {
    declaration: Option<ServiceDeclaration>,
    kind: ServiceChangeKind,
    scope_id: ScopeId,
    owner: Option<OwnerId>,
    generation: Option<Generation>,
    revision: u64,
}

impl ServiceChange {
    /// Returns the changed declaration, or `None` for a scope-wide change.
    pub fn declaration(&self) -> Option<ServiceDeclaration> {
        self.declaration.clone()
    }

    /// Returns the kind of change.
    pub const fn kind(&self) -> ServiceChangeKind {
        self.kind
    }

    /// Returns the scope in which the change happened.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the activation that owned the registration, when there was one.
    pub const fn owner(&self) -> Option<OwnerId> {
        self.owner
    }

    /// Returns the generation of the registration, when there was one.
    pub const fn generation(&self) -> Option<Generation> {
        self.generation
    }

    /// Returns the monotonic revision this change produced.
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

/// A registration of interest in scope-tree changes.
///
/// The kernel registers one watch per waiting operation. The watch is a future
/// that completes when a matching change is emitted or when it is explicitly
/// notified, so a waiter never polls and never spins. Dropping the watch
/// removes it from the index; a watch that is dropped without completing
/// cannot keep the waiter alive because the index only stores a
/// [`Weak`] reference.
pub(crate) struct ScopeWatch {
    shared: Arc<WatchShared>,
    index: Arc<ScopeIndex>,
    id: u64,
    seen_revision: u64,
}

impl ScopeWatch {
    pub(crate) fn shared(&self) -> Arc<WatchShared> {
        Arc::clone(&self.shared)
    }
}

impl Future for ScopeWatch {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut TaskContext<'_>) -> Poll<()> {
        let this = self.get_mut();
        let mut inner = mutex_lock(&this.shared.inner);
        if inner.notified || inner.cancelled {
            inner.waker = None;
            return Poll::Ready(());
        }
        inner.waker = Some(context.waker().clone());
        // The revision is read before the dependency state and compared after
        // the waker is stored, so a change that lands in between makes this
        // poll ready instead of being lost.
        if this.index.revision() != this.seen_revision {
            inner.waker = None;
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

impl Drop for ScopeWatch {
    fn drop(&mut self) {
        self.index.remove_watcher(self.id);
    }
}

pub(crate) struct WatchShared {
    inner: Mutex<WatchInner>,
}

#[derive(Default)]
struct WatchInner {
    waker: Option<Waker>,
    notified: bool,
    cancelled: bool,
}

impl WatchShared {
    fn new() -> Self {
        Self {
            inner: Mutex::new(WatchInner::default()),
        }
    }

    pub(crate) fn notify(&self) {
        let waker = {
            let mut inner = mutex_lock(&self.inner);
            inner.notified = true;
            inner.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(crate) fn cancel(&self) {
        let waker = {
            let mut inner = mutex_lock(&self.inner);
            inner.cancelled = true;
            inner.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

struct WatcherEntry {
    names: BTreeSet<KernelName>,
    shared: Weak<WatchShared>,
}

type CloseHook = Arc<dyn Fn(ScopeId) + Send + Sync>;

/// How a child scope derives visibility from its ancestors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeVisibility {
    /// The scope sees its own services and, transitively, services of every
    /// ancestor up to the root. Sibling scopes are never visible.
    Inherit,
    /// The scope sees only its own services and services explicitly bridged
    /// into it. Ancestor services are not inherited, even though the scope's
    /// parent remains responsible for cascade closure.
    Isolated,
}

/// A cloneable handle to one scope in a scope tree.
///
/// A scope owns its local service registrations and its child scopes. It is
/// not an OS or scripting security boundary; it is the visibility and
/// lifecycle boundary for the kernel service registry.
///
/// # Visibility
///
/// A child created with [`ScopeVisibility::Inherit`] resolves its own
/// services first, then the services of its ancestors. A child created with
/// [`ScopeVisibility::Isolated`] resolves only its own services and
/// registrations made through [`Scope::bridge`]. Siblings never see each
/// other. A name that exists in the tree but is not visible returns
/// [`KernelErrorCode::ServiceOutsideScope`](crate::KernelErrorCode::ServiceOutsideScope),
/// while a name that exists nowhere reachable returns
/// [`KernelErrorCode::ServiceNotFound`](crate::KernelErrorCode::ServiceNotFound).
///
/// Names are unique within a scope's visible set by default. A child cannot
/// silently shadow an inherited name: registering an already visible name is
/// [`KernelErrorCode::DuplicateService`](crate::KernelErrorCode::DuplicateService).
/// Sibling scopes may each register the same name because neither is visible
/// to the other. An isolated scope may register a name that its parent has
/// because that parent service is not visible to it.
///
/// # Replacement and unregistration
///
/// [`Scope::replace`] and [`Scope::unregister`] operate only on a
/// registration owned by this exact scope. They never mutate an inherited or
/// bridged registration. Replacement is the explicit alternative to duplicate
/// registration. Every registration and replacement receives a fresh
/// [`Generation`](crate::Generation). Handles issued before a mutation keep
/// their snapshot; only future resolutions observe the new state.
///
/// # Closing
///
/// [`Scope::close`] is idempotent. It revokes this scope's services and
/// bridges, recursively closes every live child scope and removes the closed
/// scopes from the tree index. After it returns, the scope and all of its
/// descendants reject registration, replacement, unregistration, bridging,
/// child creation and resolution with
/// [`KernelErrorCode::ScopeClosed`](crate::KernelErrorCode::ScopeClosed);
/// looking up a closed scope by ID returns
/// [`KernelErrorCode::ScopeNotFound`](crate::KernelErrorCode::ScopeNotFound).
/// Already issued handles remain valid snapshots.
///
/// Two threads may race to close the same scope. Exactly one of them performs
/// the closure; the other waits until the services, the close hooks and every
/// descendant are finished, so its return carries the same postcondition. A
/// close hook that re-enters `close` on the scope being closed returns
/// immediately: the hook cannot wait for the call that is running it. A hook
/// must not close an ancestor that another thread is concurrently closing.
///
/// # Change notification
///
/// Every registration, replacement, removal and closure of a scope produces a
/// [`ServiceChange`] and advances a scope-tree revision once the registry
/// mutation has committed and its write lock has been released. The kernel uses
/// that revision plus a scope watch to wake a waiting plugin without polling,
/// and a host may read [`Scope::revision`] to tell whether anything changed
/// between two observations.
///
/// The registry uses per-scope [`RwLock`]s for service maps and a separate
/// writer mutex for tree mutations. Resolution takes only short read locks,
/// clones the entry and releases them before constructing a handle; it never
/// holds a write lock and never executes a callback under a lock.
pub struct Scope {
    state: Arc<ScopeState>,
}

impl Scope {
    /// Creates a new root scope with an empty service registry.
    ///
    /// Each call creates an independent scope tree and index. IDs are
    /// process-wide unique, so IDs from different trees do not collide.
    pub fn new_root() -> Self {
        let index = Arc::new(ScopeIndex::new());
        let state = Arc::new(ScopeState {
            id: ScopeId::allocate(),
            visibility: ScopeVisibility::Inherit,
            parent: None,
            children: Mutex::new(Vec::new()),
            services: RwLock::new(BTreeMap::new()),
            bridges: RwLock::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
            close_progress: Mutex::new(CloseProgress::default()),
            close_done: Condvar::new(),
            index,
        });
        state.index.insert(&state);
        Self { state }
    }

    /// Returns the stable identity of this scope.
    pub fn id(&self) -> ScopeId {
        self.state.id
    }

    /// Returns the visibility rule this scope was created with.
    pub fn visibility(&self) -> ScopeVisibility {
        self.state.visibility
    }

    /// Returns the parent scope ID, or `None` for a root scope.
    pub fn parent_id(&self) -> Option<ScopeId> {
        self.state.parent.as_ref().map(Scope::id)
    }

    /// Returns whether this scope has been closed.
    pub fn is_closed(&self) -> bool {
        self.state.is_closed()
    }

    /// Returns whether this scope is `ancestor` or a structural descendant of
    /// it.
    ///
    /// The walk follows the parent chain regardless of [`ScopeVisibility`]: a
    /// service-visibility boundary does not change the tree shape, and an
    /// explicit subtree event subscription is a deliberate choice by the
    /// subscriber rather than an inherited grant.
    pub(crate) fn is_within(&self, ancestor: ScopeId) -> bool {
        let mut cursor = Some(self);
        while let Some(scope) = cursor {
            if scope.id() == ancestor {
                return true;
            }
            cursor = scope.state.parent.as_ref();
        }
        false
    }

    /// Returns the current revision of this scope tree.
    ///
    /// The revision advances once per visible change and is monotonic within
    /// one tree. Two equal revisions over the same tree mean that nothing
    /// changed in between.
    pub fn revision(&self) -> u64 {
        self.state.index.revision()
    }

    pub(crate) fn index(&self) -> &Arc<ScopeIndex> {
        &self.state.index
    }

    /// Returns every live scope in this tree, ordered by identity.
    ///
    /// Closed scopes are removed from the index and are not returned. The
    /// diagnostics snapshot includes the root separately so a closed root is
    /// still reported.
    pub(crate) fn live_scopes(&self) -> Vec<Self> {
        self.state.index.live_scopes()
    }

    /// Returns the registrations this scope owns locally.
    ///
    /// The entries are shared values; the caller must not hold them past the
    /// diagnostics read. Inherited and bridged services are not included.
    pub(crate) fn local_services(&self) -> Vec<Arc<ServiceEntry>> {
        read_lock(&self.state.services).values().cloned().collect()
    }

    /// Returns this scope and the ancestors whose services it can inherit.
    ///
    /// The walk stops after an isolated scope, which is exactly the visibility
    /// rule [`Scope::resolve`] applies. The kernel uses this set to decide
    /// which plugin records and provider declarations belong to a target
    /// scope's dependency graph.
    pub(crate) fn visible_scope_ids(&self) -> Vec<ScopeId> {
        let mut visible = Vec::new();
        let mut cursor = Some(self);
        while let Some(scope) = cursor {
            visible.push(scope.id());
            if scope.visibility() == ScopeVisibility::Isolated {
                break;
            }
            cursor = scope.state.parent.as_ref();
        }
        visible
    }

    /// Registers a callback that runs once when this scope closes.
    ///
    /// The hook runs after the scope is closed and outside every registry
    /// lock. It receives the closed scope identity and must not block; the
    /// kernel uses it to cancel service waiters and to revoke event
    /// subscriptions anchored at the scope.
    pub(crate) fn add_close_hook<F>(&self, hook: F)
    where
        F: Fn(ScopeId) + Send + Sync + 'static,
    {
        self.state.index.add_close_hook(self.id(), Arc::new(hook));
    }

    /// Returns the number of child scopes that are still alive.
    ///
    /// A child that was created and then dropped no longer holds its state,
    /// so it is not counted. The parent prunes those expired references when
    /// it creates another child, so creating and discarding child scopes
    /// repeatedly does not make the parent's child list grow without bound.
    /// This is a read-only diagnostic; it does not close or revive a child.
    pub fn live_child_count(&self) -> usize {
        mutex_lock(&self.state.children)
            .iter()
            .filter(|child| child.strong_count() > 0)
            .count()
    }

    /// Creates a child scope under this scope.
    ///
    /// The child is registered in the same tree index and keeps a strong
    /// reference to its parent, so dropping every handle to the parent does
    /// not invalidate a live child's inherited visibility. The parent keeps
    /// only a weak reference to the child; without a live handle to the child
    /// or one of its descendants, dropping the child simply drops its
    /// registrations.
    ///
    /// Returns [`KernelErrorCode::ScopeClosed`](crate::KernelErrorCode::ScopeClosed)
    /// if this scope is already closed.
    pub fn create_child(&self, visibility: ScopeVisibility) -> Result<Self, KernelError> {
        let _mutation = self.mutation_guard();
        self.ensure_open()?;

        let state = Arc::new(ScopeState {
            id: ScopeId::allocate(),
            visibility,
            parent: Some(self.clone()),
            children: Mutex::new(Vec::new()),
            services: RwLock::new(BTreeMap::new()),
            bridges: RwLock::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
            close_progress: Mutex::new(CloseProgress::default()),
            close_done: Condvar::new(),
            index: Arc::clone(&self.state.index),
        });
        state.index.insert(&state);
        let mut children = mutex_lock(&self.state.children);
        children.retain(|child| child.strong_count() > 0);
        children.push(Arc::downgrade(&state));

        Ok(Self { state })
    }

    /// Finds a live scope in this scope tree by ID.
    ///
    /// Closed scopes are removed from the index and return
    /// [`KernelErrorCode::ScopeNotFound`](crate::KernelErrorCode::ScopeNotFound),
    /// as does an ID belonging to another tree.
    pub fn find_scope(&self, id: ScopeId) -> Result<Self, KernelError> {
        self.state
            .index
            .find(id)
            .ok_or_else(|| KernelError::scope_not_found(id))
    }

    /// Registers a service value under `key` in this scope.
    ///
    /// The value is shared through an [`Arc`]; the returned handle is a
    /// snapshot for this registration. Registration fails with
    /// [`KernelErrorCode::DuplicateService`](crate::KernelErrorCode::DuplicateService)
    /// when `key.name()` is already visible from this scope through a local
    /// registration, an ancestor or an explicit bridge. Registration never
    /// overwrites an existing registration, regardless of registration order.
    ///
    /// Returns [`KernelErrorCode::ScopeClosed`](crate::KernelErrorCode::ScopeClosed)
    /// if this scope is closed. A failed registration leaves the visible set
    /// unchanged.
    pub fn register<T>(
        &self,
        key: ServiceKey<T>,
        value: Arc<T>,
    ) -> Result<ServiceHandle<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let _mutation = self.mutation_guard();
        self.ensure_open()?;

        if let Some(registered_in) = self.visible_owner(key.name()) {
            return Err(KernelError::duplicate_service(
                key.name(),
                self.id(),
                registered_in,
            ));
        }

        let entry = Arc::new(ServiceEntry::new(
            key.into_name(),
            value,
            Arc::downgrade(&self.state),
            self.id(),
            OwnerId::allocate(),
            Generation::allocate(),
        ));
        let handle = entry.handle::<T>()?;
        let declaration =
            ServiceDeclaration::new(entry.name.clone(), entry.type_id, entry.type_name);
        let owner = entry.owner_activation;
        let generation = entry.generation;
        let entry_name = entry.name.clone();
        write_lock(&self.state.services).insert(entry_name, entry);
        drop(_mutation);
        self.state.index.emit(
            Some(declaration),
            ServiceChangeKind::Published,
            self.id(),
            Some(owner),
            Some(generation),
        );

        Ok(handle)
    }

    /// Explicitly replaces this scope's own registration for `key`.
    ///
    /// Only a registration owned by this exact scope can be replaced; an
    /// inherited or bridged service is not local and returns
    /// [`KernelErrorCode::ServiceNotFound`](crate::KernelErrorCode::ServiceNotFound).
    /// A local registration with the same name but a different Rust type
    /// returns
    /// [`KernelErrorCode::ServiceTypeMismatch`](crate::KernelErrorCode::ServiceTypeMismatch).
    ///
    /// The replacement receives a new [`ServiceId`](crate::ServiceId) and
    /// [`Generation`](crate::Generation). Handles issued before the call keep
    /// pointing at the old value; handles returned by this call and by later
    /// resolutions see the new value. Bridges that resolve through this
    /// registration see the replacement as well, provided its type is
    /// unchanged.
    ///
    /// Returns [`KernelErrorCode::ScopeClosed`](crate::KernelErrorCode::ScopeClosed)
    /// if this scope is closed. A failed replacement leaves the old
    /// registration in place.
    pub fn replace<T>(
        &self,
        key: ServiceKey<T>,
        value: Arc<T>,
    ) -> Result<ServiceHandle<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let _mutation = self.mutation_guard();
        self.ensure_open()?;

        let _existing = self.local_entry_required::<T>(key.clone())?;
        let entry = Arc::new(ServiceEntry::new(
            key.into_name(),
            value,
            Arc::downgrade(&self.state),
            self.id(),
            OwnerId::allocate(),
            Generation::allocate(),
        ));
        let handle = entry.handle::<T>()?;
        let declaration =
            ServiceDeclaration::new(entry.name.clone(), entry.type_id, entry.type_name);
        let owner = entry.owner_activation;
        let generation = entry.generation;
        let entry_name = entry.name.clone();
        let previous = write_lock(&self.state.services).insert(entry_name, entry);
        drop(_mutation);
        if let Some(previous) = previous {
            previous.retire();
        }
        self.state.index.emit(
            Some(declaration),
            ServiceChangeKind::Replaced,
            self.id(),
            Some(owner),
            Some(generation),
        );

        Ok(handle)
    }

    /// Removes this scope's own registration for `key`.
    ///
    /// Only a registration owned by this exact scope can be removed. An
    /// inherited or bridged service returns
    /// [`KernelErrorCode::ServiceNotFound`](crate::KernelErrorCode::ServiceNotFound).
    /// A local registration with the same name but a different Rust type
    /// returns
    /// [`KernelErrorCode::ServiceTypeMismatch`](crate::KernelErrorCode::ServiceTypeMismatch).
    ///
    /// Already issued handles remain valid snapshots. Future resolutions,
    /// including resolutions through bridges, no longer find this
    /// registration. Returns
    /// [`KernelErrorCode::ScopeClosed`](crate::KernelErrorCode::ScopeClosed)
    /// if this scope is closed. A failed unregistration leaves the
    /// registration in place.
    pub fn unregister<T>(&self, key: ServiceKey<T>) -> Result<(), KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let _mutation = self.mutation_guard();
        self.ensure_open()?;

        let _existing = self.local_entry_required::<T>(key.clone())?;
        let removed = write_lock(&self.state.services).remove(key.name());
        drop(_mutation);
        if let Some(removed) = removed {
            let declaration =
                ServiceDeclaration::new(removed.name.clone(), removed.type_id, removed.type_name);
            let owner = removed.owner_activation;
            let generation = removed.generation;
            removed.retire();
            self.state.index.emit(
                Some(declaration),
                ServiceChangeKind::Revoked,
                self.id(),
                Some(owner),
                Some(generation),
            );
        }

        Ok(())
    }

    /// Resolves `key` to a typed snapshot handle.
    ///
    /// Resolution checks, in order, the visible registrations and bridges of
    /// this scope and its ancestors. It then distinguishes:
    ///
    /// - no matching name anywhere in the tree:
    ///   [`KernelErrorCode::ServiceNotFound`](crate::KernelErrorCode::ServiceNotFound);
    /// - a visible name whose Rust type differs from `T`:
    ///   [`KernelErrorCode::ServiceTypeMismatch`](crate::KernelErrorCode::ServiceTypeMismatch)
    ///   with both type names;
    /// - a name registered in the tree but hidden by sibling isolation or an
    ///   isolated scope boundary:
    ///   [`KernelErrorCode::ServiceOutsideScope`](crate::KernelErrorCode::ServiceOutsideScope);
    /// - a closed scope:
    ///   [`KernelErrorCode::ScopeClosed`](crate::KernelErrorCode::ScopeClosed).
    ///
    /// The returned handle keeps its value, ID, generation and owning scope
    /// after later replacement, unregistration or scope closure. Resolution
    /// does not hold a write lock and does not invoke user code.
    pub fn resolve<T>(&self, key: ServiceKey<T>) -> Result<ServiceHandle<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let entry = self.resolve_entry(key)?;
        entry.handle::<T>()
    }

    /// Resolves `key` and acquires a lease that protects the registration
    /// until the returned value is dropped.
    ///
    /// This has the same visibility and type rules as [`Scope::resolve`], but
    /// it additionally fails with
    /// [`KernelErrorCode::ServiceNotFound`](crate::KernelErrorCode::ServiceNotFound)
    /// when the registration was retired between lookup and lease acquisition.
    /// A registration is retired when it is replaced, unregistered, revoked by
    /// an effect group or cleared by scope closure; a concurrent drain then
    /// waits for every lease that was already acquired.
    ///
    /// Acquiring a lease does not block synchronous reads or later
    /// resolutions. Resolution still takes only short read locks; the lease
    /// state uses one atomic counter and a waker slot.
    pub fn resolve_leased<T>(&self, key: ServiceKey<T>) -> Result<LeasedService<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let name = key.name().to_owned();
        let entry = self.resolve_entry(key)?;
        let lease = entry
            .lease()
            .ok_or_else(|| KernelError::service_not_found(name, self.id()))?;
        let handle = entry.handle::<T>()?;
        Ok(LeasedService::new(handle, lease))
    }

    /// Returns the number of active leases on a registration owned by this
    /// exact scope.
    ///
    /// `None` means this scope no longer holds a local registration with that
    /// identity, which is also what an already revoked registration reports.
    /// Handles and leases that still exist report their own count through
    /// [`ServiceHandle::active_lease_count`](crate::ServiceHandle::active_lease_count)
    /// and [`ServiceLease::active_lease_count`](crate::ServiceLease::active_lease_count).
    pub fn active_lease_count(&self, service: ServiceId) -> Option<usize> {
        read_lock(&self.state.services)
            .values()
            .find(|entry| entry.id == service)
            .map(|entry| entry.lease_state.active_count())
    }

    pub(crate) fn stage_service<T>(
        &self,
        key: ServiceKey<T>,
        value: Arc<T>,
        owner: OwnerId,
        generation: Generation,
    ) -> Result<Arc<ServiceEntry>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.ensure_open()?;
        Ok(Arc::new(ServiceEntry::new(
            key.into_name(),
            value,
            Arc::downgrade(&self.state),
            self.id(),
            owner,
            generation,
        )))
    }

    /// Publishes one activation's staged services and retires the listed owners.
    ///
    /// The push path applies the same type rule as [`Scope::replace`]: a staged
    /// name that replaces a retiring registration must keep that registration's
    /// Rust type, otherwise the whole set is rejected with
    /// [`KernelErrorCode::ServiceTypeMismatch`](crate::KernelErrorCode::ServiceTypeMismatch)
    /// before anything is mutated. A retiring registration whose name is not
    /// staged again is removed with a [`ServiceChangeKind::Revoked`] change, so a
    /// reload that shrinks its `provides` list is observable through the tree
    /// revision instead of disappearing silently.
    ///
    /// Every emitted change is returned in publication order so the caller can
    /// inspect what one commit produced.
    pub(crate) fn publish_staged(
        &self,
        entries: &[Arc<ServiceEntry>],
        retire_owners: &[OwnerId],
    ) -> Result<Vec<ServiceChange>, KernelError> {
        let _mutation = self.mutation_guard();
        self.ensure_open()?;

        let mut staged_names = BTreeMap::new();
        for entry in entries {
            if staged_names.insert(entry.name.clone(), entry.id).is_some() {
                return Err(KernelError::duplicate_service(
                    entry.name.clone(),
                    self.id(),
                    self.id(),
                ));
            }
        }

        let mut replacements = BTreeSet::new();
        for entry in entries {
            if let Some(existing) = self.visible_entry(entry.name.as_str()) {
                if !retire_owners.contains(&existing.owner_activation) {
                    return Err(KernelError::duplicate_service(
                        entry.name.clone(),
                        self.id(),
                        existing.owner_id,
                    ));
                }
                if existing.type_id != entry.type_id {
                    return Err(KernelError::service_type_mismatch(
                        entry.name.clone(),
                        entry.type_name,
                        existing.type_name,
                        self.id(),
                    ));
                }
                replacements.insert(entry.name.clone());
            }
        }

        let mut retired = Vec::new();
        let mut services = write_lock(&self.state.services);
        services.retain(|_, entry| {
            if retire_owners.contains(&entry.owner_activation) {
                entry.retire();
                retired.push(Arc::clone(entry));
                false
            } else {
                true
            }
        });
        for entry in entries {
            services.insert(entry.name.clone(), Arc::clone(entry));
        }
        drop(services);
        drop(_mutation);

        let mut changes = Vec::with_capacity(entries.len() + retired.len());
        for entry in entries {
            let declaration =
                ServiceDeclaration::new(entry.name.clone(), entry.type_id, entry.type_name);
            let kind = if replacements.contains(&entry.name) {
                ServiceChangeKind::Replaced
            } else {
                ServiceChangeKind::Published
            };
            changes.push(self.state.index.emit(
                Some(declaration),
                kind,
                self.id(),
                Some(entry.owner_activation),
                Some(entry.generation),
            ));
        }
        for entry in retired {
            if staged_names.contains_key(&entry.name) {
                continue;
            }
            let declaration =
                ServiceDeclaration::new(entry.name.clone(), entry.type_id, entry.type_name);
            changes.push(self.state.index.emit(
                Some(declaration),
                ServiceChangeKind::Revoked,
                self.id(),
                Some(entry.owner_activation),
                Some(entry.generation),
            ));
        }

        Ok(changes)
    }

    pub(crate) fn retract_published(&self, entries: &[Arc<ServiceEntry>]) {
        let revoked = {
            let mut services = write_lock(&self.state.services);
            let mut revoked = Vec::new();
            for entry in entries {
                let matches = services
                    .get(&entry.name)
                    .map(|registered| registered.id == entry.id)
                    .unwrap_or(false);
                if matches {
                    if let Some(removed) = services.remove(&entry.name) {
                        removed.retire();
                        revoked.push(removed);
                    }
                }
            }
            revoked
        };
        for removed in revoked {
            self.emit_revocation(&removed);
        }
    }

    pub(crate) fn remove_registration(&self, name: &KernelName, service: ServiceId) -> bool {
        let removed = {
            let mut services = write_lock(&self.state.services);
            let matches = services
                .get(name)
                .map(|entry| entry.id == service)
                .unwrap_or(false);
            if matches {
                services.remove(name)
            } else {
                None
            }
        };
        match removed {
            Some(removed) => {
                removed.retire();
                self.emit_revocation(&removed);
                true
            }
            None => false,
        }
    }

    fn emit_revocation(&self, removed: &ServiceEntry) {
        let declaration =
            ServiceDeclaration::new(removed.name.clone(), removed.type_id, removed.type_name);
        self.state.index.emit(
            Some(declaration),
            ServiceChangeKind::Revoked,
            self.id(),
            Some(removed.owner_activation),
            Some(removed.generation),
        );
    }

    pub(crate) fn resolve_declaration(
        &self,
        name: &str,
        type_id: TypeId,
        type_name: &'static str,
        excluded_owner: Option<OwnerId>,
    ) -> Result<Arc<ServiceEntry>, KernelError> {
        self.ensure_open()?;

        let mut visible_scopes = Vec::new();
        let mut cursor = Some(self);
        while let Some(scope) = cursor {
            visible_scopes.push(scope.id());

            if let Some(entry) = scope.local_entry(name) {
                if excluded_owner != Some(entry.owner_activation) {
                    if entry.type_id == type_id {
                        return Ok(entry);
                    }
                    return Err(KernelError::service_type_mismatch(
                        name,
                        type_name,
                        entry.type_name,
                        self.id(),
                    ));
                }
            }

            if let Some(bridge) = scope.bridge_entry(name) {
                if let Some(entry) =
                    scope.lookup_bridged_declaration(&bridge, name, type_id, type_name)?
                {
                    return Ok(entry);
                }
            }

            if scope.visibility() == ScopeVisibility::Isolated {
                break;
            }
            cursor = scope.state.parent.as_ref();
        }

        if let Some(registered_in) = self.find_outside_registration(name, &visible_scopes) {
            return Err(KernelError::service_outside_scope(
                name,
                self.id(),
                registered_in,
            ));
        }

        Err(KernelError::service_not_found(name, self.id()))
    }

    fn visible_entry(&self, name: &str) -> Option<Arc<ServiceEntry>> {
        let mut cursor = Some(self);
        while let Some(scope) = cursor {
            if let Some(entry) = scope.local_entry(name) {
                return Some(entry);
            }
            if let Some(bridge) = scope.bridge_entry(name) {
                if let Some(entry) = live_bridge_entry(&bridge) {
                    return Some(entry);
                }
            }
            if scope.visibility() == ScopeVisibility::Isolated {
                break;
            }
            cursor = scope.state.parent.as_ref();
        }
        None
    }

    /// Explicitly bridges one service from `source` into this scope.
    ///
    /// A bridge is the only way for an isolated scope to see a service that
    /// is not registered locally. It is also available on inheriting scopes
    /// for an explicit extra grant, but a name that is already visible cannot
    /// be bridged twice and returns
    /// [`KernelErrorCode::DuplicateService`](crate::KernelErrorCode::DuplicateService).
    ///
    /// The bridge records the source scope and the registration's owning
    /// scope. It follows a same-name, same-type replacement at the origin,
    /// reports a type mismatch if the origin later holds a different type,
    /// and becomes unavailable when either the source scope or the owning
    /// scope closes, or when the service is unregistered at the origin. A
    /// bridge does not copy the value into this scope's local registry, so it
    /// cannot be replaced or unregistered here.
    ///
    /// `source` is resolved using its own visibility rules. Returns
    /// [`KernelErrorCode::ScopeClosed`](crate::KernelErrorCode::ScopeClosed)
    /// if this scope or the source is closed, and the usual not-found,
    /// outside-scope or type-mismatch error if the source cannot resolve
    /// `key`.
    pub fn bridge<T>(&self, source: &Self, key: ServiceKey<T>) -> Result<(), KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let _mutation = self.mutation_guard();
        self.ensure_open()?;

        if let Some(registered_in) = self.visible_owner(key.name()) {
            return Err(KernelError::duplicate_service(
                key.name(),
                self.id(),
                registered_in,
            ));
        }

        let entry = source.resolve_entry(key.clone())?;
        let bridge = Arc::new(BridgeEntry {
            source: Arc::downgrade(&source.state),
            owner: entry.owner.clone(),
            owner_id: entry.owner_id,
            name: key.name_value().clone(),
            type_id: entry.type_id,
            type_name: entry.type_name,
        });
        let name = bridge.name.clone();
        write_lock(&self.state.bridges).insert(name, bridge);

        Ok(())
    }

    /// Closes this scope and recursively closes all live descendants.
    ///
    /// Closing is idempotent. The scope immediately rejects new registrations,
    /// replacements, unregistrations, bridges, child creation and
    /// resolutions; closes its children; clears its local services and
    /// bridges; and removes itself and its descendants from the tree index.
    /// Handles issued before closure remain valid value snapshots.
    ///
    /// A concurrent caller blocks until the first closer has finished the
    /// services, every close hook and every descendant, so its return means the
    /// whole subtree is closed. A close hook that calls `close` on this same
    /// scope re-enters without waiting; anything else would wait for its own
    /// caller.
    ///
    /// Closing a scope does not close its parent or its siblings. Registered
    /// close hooks run once each, after the scope is closed and outside every
    /// registry lock, so a hook may read the registry or wake a waiter.
    pub fn close(&self) {
        let current = std::thread::current().id();
        {
            let mut progress = mutex_lock(&self.state.close_progress);
            if progress.completed {
                return;
            }
            if progress.owner == Some(current) {
                return;
            }
            while progress.owner.is_some() && !progress.completed {
                progress = match self.state.close_done.wait(progress) {
                    Ok(progress) => progress,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
            if progress.completed {
                return;
            }
            progress.owner = Some(current);
        }
        // The guard owns completion, not just the happy path. A panic from a
        // path this function does not isolate (a poisoned kernel lock, a
        // broken invariant) still wakes every waiter instead of leaving them
        // parked forever on a scope whose owner unwound.
        let _completion = CloseOwnerGuard {
            state: Arc::clone(&self.state),
        };

        let children = {
            let _mutation = self.mutation_guard();
            if self.state.closed.swap(true, Ordering::AcqRel) {
                // Only one caller can own the closure, so this is a defensive
                // branch: the scope was already closed by another path. The
                // guard still completes the progress for any waiter.
                return;
            }

            retire_map(&self.state.services);
            clear_map(&self.state.bridges);
            self.state.index.remove(self.id());

            let mut children = mutex_lock(&self.state.children);
            std::mem::take(&mut *children)
        };

        let close_hooks = self.state.index.take_close_hooks(self.id());
        self.state
            .index
            .emit(None, ServiceChangeKind::ScopeClosed, self.id(), None, None);
        for hook in close_hooks {
            if catch_sync(|| hook(self.id())).is_err() {
                self.record_close_hook_panic();
            }
        }

        for child in children {
            if let Some(child) = child.upgrade() {
                Self { state: child }.close();
            }
        }
    }

    fn record_close_hook_panic(&self) {
        let mut progress = mutex_lock(&self.state.close_progress);
        progress.failures.push(PanicPayload);
    }

    fn ensure_open(&self) -> Result<(), KernelError> {
        if self.state.is_closed() {
            Err(KernelError::scope_closed(self.id()))
        } else {
            Ok(())
        }
    }

    fn mutation_guard(&self) -> MutexGuard<'_, ()> {
        mutex_lock(&self.state.index.mutation)
    }

    fn local_entry(&self, name: &str) -> Option<Arc<ServiceEntry>> {
        read_lock(&self.state.services).get(name).cloned()
    }

    fn bridge_entry(&self, name: &str) -> Option<Arc<BridgeEntry>> {
        read_lock(&self.state.bridges).get(name).cloned()
    }

    fn visible_owner(&self, name: &str) -> Option<ScopeId> {
        let mut cursor = Some(self);
        while let Some(scope) = cursor {
            if let Some(entry) = scope.local_entry(name) {
                return Some(entry.owner_id);
            }
            if let Some(bridge) = scope.bridge_entry(name) {
                if live_bridge_entry(&bridge).is_some() {
                    return Some(bridge.owner_id);
                }
            }
            if scope.visibility() == ScopeVisibility::Isolated {
                break;
            }
            cursor = scope.state.parent.as_ref();
        }
        None
    }

    fn resolve_entry<T>(&self, key: ServiceKey<T>) -> Result<Arc<ServiceEntry>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.ensure_open()?;

        let mut visible_scopes = Vec::new();
        let mut cursor = Some(self);
        while let Some(scope) = cursor {
            visible_scopes.push(scope.id());

            if let Some(entry) = scope.local_entry(key.name()) {
                if entry.type_id == key.type_id() {
                    return Ok(entry);
                }
                return Err(KernelError::service_type_mismatch(
                    key.name(),
                    key.type_name(),
                    entry.type_name,
                    self.id(),
                ));
            }

            if let Some(bridge) = scope.bridge_entry(key.name()) {
                if let Some(entry) = scope.lookup_bridged(&bridge, &key)? {
                    return Ok(entry);
                }
            }

            if scope.visibility() == ScopeVisibility::Isolated {
                break;
            }
            cursor = scope.state.parent.as_ref();
        }

        if let Some(registered_in) = self.find_outside_registration(key.name(), &visible_scopes) {
            return Err(KernelError::service_outside_scope(
                key.name(),
                self.id(),
                registered_in,
            ));
        }

        Err(KernelError::service_not_found(key.name(), self.id()))
    }

    fn lookup_bridged<T>(
        &self,
        bridge: &BridgeEntry,
        key: &ServiceKey<T>,
    ) -> Result<Option<Arc<ServiceEntry>>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let entry = match live_bridge_entry(bridge) {
            Some(entry) => entry,
            None => return Ok(None),
        };

        if bridge.type_id != key.type_id() {
            return Err(KernelError::service_type_mismatch(
                key.name(),
                key.type_name(),
                bridge.type_name,
                self.id(),
            ));
        }

        if entry.type_id != key.type_id() {
            return Err(KernelError::service_type_mismatch(
                key.name(),
                key.type_name(),
                entry.type_name,
                self.id(),
            ));
        }

        Ok(Some(entry))
    }

    fn lookup_bridged_declaration(
        &self,
        bridge: &BridgeEntry,
        name: &str,
        type_id: TypeId,
        type_name: &'static str,
    ) -> Result<Option<Arc<ServiceEntry>>, KernelError> {
        let entry = match live_bridge_entry(bridge) {
            Some(entry) => entry,
            None => return Ok(None),
        };

        if bridge.type_id != type_id {
            return Err(KernelError::service_type_mismatch(
                name,
                type_name,
                bridge.type_name,
                self.id(),
            ));
        }

        if entry.type_id != type_id {
            return Err(KernelError::service_type_mismatch(
                name,
                type_name,
                entry.type_name,
                self.id(),
            ));
        }

        Ok(Some(entry))
    }

    fn find_outside_registration(&self, name: &str, visible_scopes: &[ScopeId]) -> Option<ScopeId> {
        self.state
            .index
            .live_scopes()
            .into_iter()
            .filter(|scope| !visible_scopes.contains(&scope.id()))
            .find(|scope| scope.local_entry(name).is_some())
            .map(|scope| scope.id())
    }

    fn local_entry_required<T>(&self, key: ServiceKey<T>) -> Result<Arc<ServiceEntry>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let entry = self
            .local_entry(key.name())
            .ok_or_else(|| KernelError::service_not_found(key.name(), self.id()))?;
        if entry.type_id != key.type_id() {
            return Err(KernelError::service_type_mismatch(
                key.name(),
                key.type_name(),
                entry.type_name,
                self.id(),
            ));
        }
        Ok(entry)
    }
}

impl Clone for Scope {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl fmt::Debug for Scope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Scope")
            .field("id", &self.state.id)
            .field("visibility", &self.state.visibility)
            .field("parent", &self.parent_id())
            .field("closed", &self.state.is_closed())
            .finish_non_exhaustive()
    }
}

pub(crate) struct ScopeState {
    id: ScopeId,
    visibility: ScopeVisibility,
    parent: Option<Scope>,
    children: Mutex<Vec<Weak<ScopeState>>>,
    services: RwLock<ServiceMap>,
    bridges: RwLock<BridgeMap>,
    closed: AtomicBool,
    close_progress: Mutex<CloseProgress>,
    close_done: Condvar,
    index: Arc<ScopeIndex>,
}

/// Which caller owns the closure of one scope, and whether it finished.
#[derive(Default)]
struct CloseProgress {
    owner: Option<std::thread::ThreadId>,
    completed: bool,
    failures: Vec<PanicPayload>,
}

/// Completes one scope closure when the owning call exits for any reason.
struct CloseOwnerGuard {
    state: Arc<ScopeState>,
}

impl Drop for CloseOwnerGuard {
    fn drop(&mut self) {
        let mut progress = mutex_lock(&self.state.close_progress);
        progress.owner = None;
        progress.completed = true;
        drop(progress);
        self.state.close_done.notify_all();
    }
}

impl ScopeState {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

struct BridgeEntry {
    source: Weak<ScopeState>,
    owner: Weak<ScopeState>,
    owner_id: ScopeId,
    name: KernelName,
    type_id: TypeId,
    type_name: &'static str,
}

pub(crate) struct ScopeIndex {
    mutation: Mutex<()>,
    scopes: RwLock<BTreeMap<ScopeId, Weak<ScopeState>>>,
    revision: AtomicU64,
    next_watcher: AtomicU64,
    watchers: Mutex<BTreeMap<u64, WatcherEntry>>,
    close_hooks: Mutex<BTreeMap<ScopeId, Vec<CloseHook>>>,
}

impl ScopeIndex {
    fn new() -> Self {
        Self {
            mutation: Mutex::new(()),
            scopes: RwLock::new(BTreeMap::new()),
            revision: AtomicU64::new(0),
            next_watcher: AtomicU64::new(1),
            watchers: Mutex::new(BTreeMap::new()),
            close_hooks: Mutex::new(BTreeMap::new()),
        }
    }

    fn insert(&self, state: &Arc<ScopeState>) {
        let _previous = write_lock(&self.scopes).insert(state.id, Arc::downgrade(state));
    }

    fn remove(&self, id: ScopeId) {
        let _removed = write_lock(&self.scopes).remove(&id);
    }

    fn find(&self, id: ScopeId) -> Option<Scope> {
        let state = read_lock(&self.scopes).get(&id).and_then(Weak::upgrade)?;
        if state.is_closed() {
            return None;
        }
        Some(Scope { state })
    }

    fn live_scopes(&self) -> Vec<Scope> {
        let weak_scopes = read_lock(&self.scopes)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        weak_scopes
            .into_iter()
            .filter_map(|weak| weak.upgrade())
            .filter(|state| !state.is_closed())
            .map(|state| Scope { state })
            .collect()
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub(crate) fn watch(self: &Arc<Self>, names: BTreeSet<KernelName>) -> ScopeWatch {
        let id = self.next_watcher.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(WatchShared::new());
        let mut watchers = mutex_lock(&self.watchers);
        watchers.retain(|_, entry| entry.shared.strong_count() > 0);
        watchers.insert(
            id,
            WatcherEntry {
                names,
                shared: Arc::downgrade(&shared),
            },
        );
        drop(watchers);
        ScopeWatch {
            shared,
            index: Arc::clone(self),
            id,
            seen_revision: self.revision(),
        }
    }

    fn remove_watcher(&self, id: u64) {
        let _removed = mutex_lock(&self.watchers).remove(&id);
    }

    /// Records one change and wakes every watcher interested in it.
    ///
    /// The wakers are collected under the watcher lock and woken after it is
    /// released, so nothing a waker does can re-enter the index lock.
    fn emit(
        &self,
        declaration: Option<ServiceDeclaration>,
        kind: ServiceChangeKind,
        scope: ScopeId,
        owner: Option<OwnerId>,
        generation: Option<Generation>,
    ) -> ServiceChange {
        let revision = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        let change = ServiceChange {
            declaration,
            kind,
            scope_id: scope,
            owner,
            generation,
            revision,
        };
        let wakers = {
            let watchers = mutex_lock(&self.watchers);
            watchers
                .values()
                .filter(|entry| match change.declaration.as_ref() {
                    Some(declaration) => entry.names.contains(declaration.name()),
                    None => true,
                })
                .filter_map(|entry| entry.shared.upgrade())
                .collect::<Vec<_>>()
        };
        for shared in wakers {
            shared.notify();
        }
        change
    }

    fn add_close_hook(&self, scope: ScopeId, hook: CloseHook) {
        mutex_lock(&self.close_hooks)
            .entry(scope)
            .or_default()
            .push(hook);
    }

    fn take_close_hooks(&self, scope: ScopeId) -> Vec<CloseHook> {
        mutex_lock(&self.close_hooks)
            .remove(&scope)
            .unwrap_or_default()
    }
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

fn live_bridge_entry(bridge: &BridgeEntry) -> Option<Arc<ServiceEntry>> {
    let source = bridge.source.upgrade()?;
    if source.is_closed() {
        return None;
    }

    let owner = bridge.owner.upgrade()?;
    if owner.is_closed() {
        return None;
    }

    let entry = read_lock(&owner.services).get(&bridge.name).cloned()?;
    Some(entry)
}

fn clear_map<T>(lock: &RwLock<BTreeMap<KernelName, T>>) {
    write_lock(lock).clear();
}

fn retire_map(lock: &RwLock<ServiceMap>) {
    let mut services = write_lock(lock);
    for entry in services.values() {
        entry.retire();
    }
    services.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    fn expect_ok<T>(result: Result<T, KernelError>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("expected success, got {error}"),
        }
    }

    fn expect_error<T>(result: Result<T, KernelError>) -> KernelError {
        match result {
            Ok(_) => panic!("expected an error, got a successful result"),
            Err(error) => error,
        }
    }

    fn staged<T: Send + Sync + 'static>(
        scope: &Scope,
        name: &str,
        value: T,
        owner: OwnerId,
        generation: Generation,
    ) -> Arc<ServiceEntry> {
        expect_ok(scope.stage_service(
            ServiceKey::<T>::from_name(name.to_owned()),
            Arc::new(value),
            owner,
            generation,
        ))
    }

    #[test]
    fn creating_and_dropping_children_does_not_grow_the_parent_child_index() {
        let root = Scope::new_root();
        for _ in 0..1_024 {
            let child = match root.create_child(ScopeVisibility::Inherit) {
                Ok(child) => child,
                Err(error) => panic!("child creation failed: {error}"),
            };
            drop(child);
        }

        let stored = mutex_lock(&root.state.children).len();
        assert!(
            stored <= 1,
            "the parent retained {stored} child slots after repeated create/drop churn"
        );
        assert_eq!(root.live_child_count(), 0);
    }

    #[test]
    fn publishing_a_smaller_staged_set_revokes_the_dropped_name_and_advances_the_revision() {
        let root = Scope::new_root();
        let child = expect_ok(root.create_child(ScopeVisibility::Inherit));
        let owner = OwnerId::allocate();
        let first = vec![
            staged(&child, "kept", 1_u32, owner, Generation::allocate()),
            staged(&child, "dropped", 2_u32, owner, Generation::allocate()),
        ];
        let changes = expect_ok(child.publish_staged(&first, &[]));
        assert_eq!(
            changes.iter().map(ServiceChange::kind).collect::<Vec<_>>(),
            vec![ServiceChangeKind::Published, ServiceChangeKind::Published]
        );
        let revision = child.revision();
        assert_eq!(revision, changes.last().map_or(0, ServiceChange::revision));

        let replacement = staged(
            &child,
            "kept",
            3_u32,
            OwnerId::allocate(),
            Generation::allocate(),
        );
        let changes = expect_ok(child.publish_staged(&[replacement], &[owner]));
        assert_eq!(
            changes.iter().map(ServiceChange::kind).collect::<Vec<_>>(),
            vec![ServiceChangeKind::Replaced, ServiceChangeKind::Revoked]
        );
        let revoked = changes
            .iter()
            .find(|change| change.kind() == ServiceChangeKind::Revoked)
            .unwrap_or_else(|| panic!("the shrinking publication emitted no Revoked change"));
        assert_eq!(
            revoked
                .declaration()
                .map(|declaration| declaration.name().to_owned()),
            Some("dropped".to_owned())
        );
        assert_eq!(child.revision(), revision + 2);

        let kept = expect_ok(child.resolve(ServiceKey::<u32>::from_name("kept")));
        assert_eq!(*kept, 3);
        let error = expect_error(child.resolve(ServiceKey::<u32>::from_name("dropped")));
        assert_eq!(error.code(), crate::KernelErrorCode::ServiceNotFound);
    }

    #[test]
    fn a_staged_replacement_cannot_change_the_service_type() {
        let root = Scope::new_root();
        let child = expect_ok(root.create_child(ScopeVisibility::Inherit));
        let owner = OwnerId::allocate();
        let entry = staged(&child, "typed", 7_u32, owner, Generation::allocate());
        expect_ok(child.publish_staged(&[entry], &[]));
        let revision = child.revision();

        let wrong = staged(
            &child,
            "typed",
            String::from("not a u32"),
            OwnerId::allocate(),
            Generation::allocate(),
        );
        let error = expect_error(child.publish_staged(&[wrong], &[owner]));
        assert_eq!(error.code(), crate::KernelErrorCode::ServiceTypeMismatch);
        assert_eq!(
            child.revision(),
            revision,
            "a rejected publication must not advance the revision"
        );
        let kept = expect_ok(child.resolve(ServiceKey::<u32>::from_name("typed")));
        assert_eq!(*kept, 7, "the old registration must stay visible");
    }

    #[test]
    fn a_panicking_close_hook_still_closes_descendants_and_wakes_waiters() {
        let root = Scope::new_root();
        let child = expect_ok(root.create_child(ScopeVisibility::Inherit));
        let key = ServiceKey::<u32>::from_name("child.service");
        let _handle = expect_ok(child.register(key.clone(), Arc::new(7_u32)));

        let hook_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let hook_release = Arc::new((Mutex::new(false), Condvar::new()));
        let entered = Arc::clone(&hook_entered);
        let release = Arc::clone(&hook_release);
        root.add_close_hook(move |_scope| {
            {
                let mut guard = mutex_lock(&entered.0);
                *guard = true;
                entered.1.notify_all();
            }
            let mut guard = mutex_lock(&release.0);
            while !*guard {
                guard = match release.1.wait(guard) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
            panic!("close-hook-secret-payload");
        });

        let first = {
            let root = root.clone();
            std::thread::spawn(move || root.close())
        };
        {
            let mut guard = mutex_lock(&hook_entered.0);
            while !*guard {
                guard = match hook_entered.1.wait(guard) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
        }

        let (finished, completion) = mpsc::channel();
        let second = {
            let root = root.clone();
            std::thread::spawn(move || {
                root.close();
                let _sent = finished.send(());
            })
        };
        assert!(
            matches!(
                completion.recv_timeout(Duration::from_millis(500)),
                Err(RecvTimeoutError::Timeout)
            ),
            "a concurrent close returned before the panicking hook finished"
        );

        {
            let mut guard = mutex_lock(&hook_release.0);
            *guard = true;
            hook_release.1.notify_all();
        }
        match first.join() {
            Ok(()) => {}
            Err(_) => panic!("a caught close-hook panic escaped the closing thread"),
        }
        match completion.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => {}
            Err(_) => panic!("the waiting close did not finish after the hook panicked"),
        }
        match second.join() {
            Ok(()) => {}
            Err(_) => panic!("the waiting close thread panicked"),
        }

        assert!(root.is_closed());
        assert!(
            child.is_closed(),
            "a hook panic must not skip child closure"
        );
        assert_eq!(
            expect_error(child.resolve(key)).code(),
            crate::KernelErrorCode::ScopeClosed
        );
        let recorded = mutex_lock(&root.state.close_progress).failures.len();
        assert_eq!(recorded, 1, "the close-hook panic must be recorded once");

        // A second close is idempotent, and an unrelated scope tree still works.
        root.close();
        let other = Scope::new_root();
        let other_child = expect_ok(other.create_child(ScopeVisibility::Inherit));
        let _other_handle = expect_ok(other_child.register(
            ServiceKey::<u32>::from_name("other.service"),
            Arc::new(9_u32),
        ));
        other.close();
        assert!(other.is_closed());
        assert!(other_child.is_closed());
    }

    #[test]
    fn concurrent_close_callers_wait_until_the_tree_and_hooks_finish() {
        let root = Scope::new_root();
        let child = expect_ok(root.create_child(ScopeVisibility::Inherit));
        let hook_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let hook_release = Arc::new((Mutex::new(false), Condvar::new()));
        let hook_runs = Arc::new(AtomicUsize::new(0));

        let reentrant = root.clone();
        let entered = Arc::clone(&hook_entered);
        let release = Arc::clone(&hook_release);
        let runs = Arc::clone(&hook_runs);
        root.add_close_hook(move |_scope| {
            runs.fetch_add(1, Ordering::SeqCst);
            // A hook that closes its own scope must return instead of waiting
            // for the close call that is running it.
            reentrant.close();
            {
                let mut guard = mutex_lock(&entered.0);
                *guard = true;
                entered.1.notify_all();
            }
            let mut guard = mutex_lock(&release.0);
            while !*guard {
                guard = match release.1.wait(guard) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
        });

        let first = {
            let root = root.clone();
            std::thread::spawn(move || root.close())
        };
        {
            let mut guard = mutex_lock(&hook_entered.0);
            while !*guard {
                guard = match hook_entered.1.wait(guard) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
        }

        let (started, beginning) = mpsc::channel();
        let (finished, completion) = mpsc::channel();
        let second = {
            let root = root.clone();
            std::thread::spawn(move || {
                let _sent = started.send(());
                root.close();
                let _sent = finished.send(());
            })
        };
        match beginning.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => {}
            Err(error) => panic!("the second close thread did not start: {error}"),
        }
        assert!(
            matches!(
                completion.recv_timeout(Duration::from_millis(500)),
                Err(RecvTimeoutError::Timeout)
            ),
            "a concurrent close returned before the close hook finished"
        );

        {
            let mut guard = mutex_lock(&hook_release.0);
            *guard = true;
            hook_release.1.notify_all();
        }
        match completion.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => {}
            Err(_) => panic!("the concurrent close did not finish"),
        }
        match first.join() {
            Ok(()) => {}
            Err(_) => panic!("the first close thread panicked"),
        }
        match second.join() {
            Ok(()) => {}
            Err(_) => panic!("the second close thread panicked"),
        }

        assert_eq!(hook_runs.load(Ordering::SeqCst), 1);
        assert!(root.is_closed());
        assert!(child.is_closed());
        assert_eq!(root.live_child_count(), 0);
        // A later close is idempotent and returns immediately.
        root.close();
    }
}
