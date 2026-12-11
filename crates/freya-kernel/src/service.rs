//! Typed service keys, resolved service handles and the erased registry entry
//! shared with the scope implementation.

use std::any::{type_name, Any, TypeId};
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};

use crate::error::KernelError;
use crate::id::{Generation, KernelName, OwnerId, ScopeId, ServiceId};
use crate::scope::ScopeState;

/// A type-safe key for registering and resolving one service.
///
/// A key has two identities:
///
/// - a stable service name (a [`KernelName`], used for duplicate detection,
///   bridging and diagnostics);
/// - the Rust type `T`, checked through [`TypeId`] and reported through
///   [`type_name`].
///
/// Registering with one key and resolving with another key that has the same
/// name but a different `T` produces a
/// [`KernelErrorCode::ServiceTypeMismatch`](crate::KernelErrorCode::ServiceTypeMismatch)
/// that names both types. Reusing the same key value is the intended usage;
/// declaring two keys with the same name is how a deliberate type clash is
/// expressed and rejected.
///
/// `T` may be unsized, so a trait object can be registered as a service.
/// Service values must be [`Send`] and [`Sync`] because resolution shares them
/// across threads.
///
/// The key is `Clone` rather than `Copy` because a runtime-created name owns
/// or shares its text. [`ServiceKey::new`] remains a `const fn` for built-in
/// static names; [`ServiceKey::from_name`] accepts a [`String`] or
/// [`std::sync::Arc<str>`] without leaking it. The key is not tied to a scope
/// or registry and does not carry a value by itself.
pub struct ServiceKey<T: ?Sized + Send + Sync + 'static> {
    name: KernelName,
    marker: PhantomData<fn() -> T>,
}

impl<T: ?Sized + Send + Sync + 'static> ServiceKey<T> {
    /// Creates a key for the stable service `name` and Rust type `T`.
    ///
    /// The name should be unique for the service's meaning, for example
    /// `"freya.runtime.event_log"`. The key does not register anything; it is
    /// only an identity used by [`Scope::register`](crate::Scope::register)
    /// and [`Scope::resolve`](crate::Scope::resolve).
    pub const fn new(name: &'static str) -> Self {
        Self {
            name: KernelName::new(name),
            marker: PhantomData,
        }
    }

    /// Creates a key from any name representation.
    pub fn from_name(name: impl Into<KernelName>) -> Self {
        Self {
            name: name.into(),
            marker: PhantomData,
        }
    }

    /// Returns the stable service name used for registry lookups and
    /// diagnostics.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    pub(crate) fn into_name(self) -> KernelName {
        self.name
    }

    pub(crate) fn name_value(&self) -> &KernelName {
        &self.name
    }

    /// Returns the Rust type name used in diagnostics and type-mismatch
    /// errors.
    pub fn type_name(&self) -> &'static str {
        type_name::<T>()
    }

    pub(crate) fn type_id(&self) -> TypeId {
        TypeId::of::<T>()
    }
}

impl<T: ?Sized + Send + Sync + 'static> Clone for ServiceKey<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            marker: PhantomData,
        }
    }
}

impl<T: ?Sized + Send + Sync + 'static> PartialEq for ServiceKey<T> {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl<T: ?Sized + Send + Sync + 'static> Eq for ServiceKey<T> {}

impl<T: ?Sized + Send + Sync + 'static> fmt::Debug for ServiceKey<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServiceKey")
            .field("name", &self.name)
            .field("type", &self.type_name())
            .finish()
    }
}

/// A typed, shared handle to the service value observed at resolution time.
///
/// A handle owns an [`Arc`] snapshot. Replacement, unregistration or closing
/// the owning scope affects only future resolutions; handles already issued
/// remain valid and keep their value, [`ServiceId`], [`Generation`] and
/// owning [`ScopeId`]. A handle is not a lease: it does not keep an old
/// generation alive for drain purposes. Use [`Scope::resolve_leased`](crate::Scope::resolve_leased)
/// when the caller must keep the registration protected until it finishes.
///
/// [`ServiceHandle::active_lease_count`] reports how many leases currently
/// protect the same registration, including leases held through
/// [`LeasedService`].
///
/// Handles are cheap to clone and may be sent to other threads. They do not
/// keep a lock and do not need to be returned to the scope.
pub struct ServiceHandle<T: ?Sized + Send + Sync + 'static> {
    name: KernelName,
    service_id: ServiceId,
    generation: Generation,
    scope_id: ScopeId,
    owner: OwnerId,
    lease_state: Arc<LeaseState>,
    value: Arc<T>,
}

impl<T: ?Sized + Send + Sync + 'static> ServiceHandle<T> {
    /// Returns the stable name of the service.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Returns the identity of the registration that produced this handle.
    pub const fn id(&self) -> ServiceId {
        self.service_id
    }

    /// Returns the generation of the registration that produced this handle.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the ID of the scope that owns the registration.
    ///
    /// For a handle resolved through an explicit bridge this is the original
    /// owning scope, not the isolated scope that performed the bridge.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the activation that owns the registration.
    pub const fn owner_id(&self) -> OwnerId {
        self.owner
    }

    /// Returns the number of active leases protecting this registration.
    ///
    /// The count can be read without taking a lease and without blocking new
    /// resolutions. A drain for the registration waits until this count
    /// reaches zero.
    pub fn active_lease_count(&self) -> usize {
        self.lease_state.active.load(Ordering::Acquire)
    }

    /// Returns a borrowed reference to the scoped value snapshot.
    pub fn value(&self) -> &T {
        &self.value
    }

    /// Consumes the handle and returns the shared value snapshot.
    pub fn into_value(self) -> Arc<T> {
        self.value
    }
}

impl<T: ?Sized + Send + Sync + 'static> Clone for ServiceHandle<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            service_id: self.service_id,
            generation: self.generation,
            scope_id: self.scope_id,
            owner: self.owner,
            lease_state: Arc::clone(&self.lease_state),
            value: Arc::clone(&self.value),
        }
    }
}

impl<T: ?Sized + Send + Sync + 'static> Deref for ServiceHandle<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T: ?Sized + Send + Sync + 'static> fmt::Debug for ServiceHandle<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServiceHandle")
            .field("name", &self.name)
            .field("id", &self.service_id)
            .field("generation", &self.generation)
            .field("scope", &self.scope_id)
            .field("owner", &self.owner)
            .field("active_leases", &self.active_lease_count())
            .finish_non_exhaustive()
    }
}

/// A lease that protects one resolved service registration until it is
/// dropped.
///
/// A lease is acquired by [`Scope::resolve_leased`](crate::Scope::resolve_leased)
/// and released exactly once, when the lease is dropped. While at least one
/// lease exists, an effect drain for that registration waits for the count to
/// reach zero; the registration is already removed from future resolution by
/// then, so the lease protects the value an existing caller is using rather
/// than new admission.
///
/// A lease does not block synchronous reads. It carries no reference to the
/// scope registry lock and does not need to be returned explicitly.
#[derive(Debug)]
pub struct ServiceLease {
    name: KernelName,
    service_id: ServiceId,
    generation: Generation,
    scope_id: ScopeId,
    owner: OwnerId,
    state: Arc<LeaseState>,
}

impl ServiceLease {
    /// Returns the stable name of the leased service.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Returns the identity of the leased registration.
    pub const fn id(&self) -> ServiceId {
        self.service_id
    }

    /// Returns the generation of the leased registration.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the scope that owns the leased registration.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the activation that owns the leased registration.
    pub const fn owner_id(&self) -> OwnerId {
        self.owner
    }

    /// Returns the number of active leases on the registration, including this
    /// lease.
    pub fn active_lease_count(&self) -> usize {
        self.state.active.load(Ordering::Acquire)
    }
}

impl Drop for ServiceLease {
    fn drop(&mut self) {
        self.state.release();
    }
}

/// A typed service snapshot together with the lease that protects it.
///
/// This is the result of [`Scope::resolve_leased`](crate::Scope::resolve_leased).
/// The lease is released when this value is dropped; use [`Self::into_parts`]
/// when the handle and lease need different lifetimes.
pub struct LeasedService<T: ?Sized + Send + Sync + 'static> {
    handle: ServiceHandle<T>,
    lease: ServiceLease,
}

impl<T: ?Sized + Send + Sync + 'static> LeasedService<T> {
    pub(crate) fn new(handle: ServiceHandle<T>, lease: ServiceLease) -> Self {
        Self { handle, lease }
    }

    /// Returns the borrowed service handle.
    pub const fn handle(&self) -> &ServiceHandle<T> {
        &self.handle
    }

    /// Returns the borrowed lease.
    pub const fn lease(&self) -> &ServiceLease {
        &self.lease
    }

    /// Splits the value into its handle and its lease.
    pub fn into_parts(self) -> (ServiceHandle<T>, ServiceLease) {
        (self.handle, self.lease)
    }

    /// Returns the leased value.
    pub fn value(&self) -> &T {
        self.handle.value()
    }
}

impl<T: ?Sized + Send + Sync + 'static> Deref for LeasedService<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.handle.value()
    }
}

impl<T: ?Sized + Send + Sync + 'static> fmt::Debug for LeasedService<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LeasedService")
            .field("handle", &self.handle)
            .field("lease", &self.lease)
            .finish()
    }
}

/// A counted lease with a retire flag and a single idle waiter.
///
/// The kernel uses the same mechanism for service registrations and for event
/// handler invocations: both need "reject new acquisitions after revoke" and
/// "wake me when the last holder is gone" without taking a registry lock.
#[derive(Debug)]
pub(crate) struct LeaseState {
    active: AtomicUsize,
    retired: AtomicBool,
    waiter: Mutex<Option<Waker>>,
}

impl LeaseState {
    pub(crate) fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            retired: AtomicBool::new(false),
            waiter: Mutex::new(None),
        }
    }

    pub(crate) fn active_count(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }

    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    pub(crate) fn try_acquire(&self) -> bool {
        if self.retired.load(Ordering::Acquire) {
            return false;
        }
        self.active.fetch_add(1, Ordering::AcqRel);
        if self.retired.load(Ordering::Acquire) {
            self.release();
            return false;
        }
        true
    }

    pub(crate) fn release(&self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            let waker = lock_waiter(&self.waiter).take();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    pub(crate) fn wait(self: &Arc<Self>) -> LeaseWait {
        LeaseWait {
            state: Arc::clone(self),
        }
    }
}

pub(crate) struct LeaseWait {
    state: Arc<LeaseState>,
}

impl Future for LeaseWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut waiter = lock_waiter(&self.state.waiter);
        if self.state.active_count() == 0 {
            *waiter = None;
            Poll::Ready(())
        } else {
            *waiter = Some(context.waker().clone());
            Poll::Pending
        }
    }
}

fn lock_waiter(waiter: &Mutex<Option<Waker>>) -> std::sync::MutexGuard<'_, Option<Waker>> {
    match waiter.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub(crate) struct ServiceEntry {
    pub(crate) id: ServiceId,
    pub(crate) name: KernelName,
    pub(crate) type_id: TypeId,
    pub(crate) type_name: &'static str,
    pub(crate) value: Arc<dyn Any + Send + Sync>,
    pub(crate) owner: Weak<ScopeState>,
    pub(crate) owner_id: ScopeId,
    pub(crate) owner_activation: OwnerId,
    pub(crate) generation: Generation,
    pub(crate) lease_state: Arc<LeaseState>,
}

impl ServiceEntry {
    pub(crate) fn new<T>(
        name: KernelName,
        value: Arc<T>,
        owner: Weak<ScopeState>,
        owner_id: ScopeId,
        owner_activation: OwnerId,
        generation: Generation,
    ) -> Self
    where
        T: ?Sized + Send + Sync + 'static,
    {
        Self {
            id: ServiceId::allocate(),
            name,
            type_id: TypeId::of::<T>(),
            type_name: type_name::<T>(),
            // Wrap the Arc once more so the erased value is a sized
            // `Arc<T>`, which can be downcast even when `T` is unsized.
            value: Arc::new(value),
            owner,
            owner_id,
            owner_activation,
            generation,
            lease_state: Arc::new(LeaseState::new()),
        }
    }

    pub(crate) fn handle<T>(&self) -> Result<ServiceHandle<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let value = match Arc::clone(&self.value).downcast::<Arc<T>>() {
            Ok(value) => (*value).clone(),
            Err(_) => {
                return Err(KernelError::internal_state(
                    "a registered service value does not match its recorded type identity",
                ));
            }
        };

        Ok(ServiceHandle {
            name: self.name.clone(),
            service_id: self.id,
            generation: self.generation,
            scope_id: self.owner_id,
            owner: self.owner_activation,
            lease_state: Arc::clone(&self.lease_state),
            value,
        })
    }

    pub(crate) fn lease(&self) -> Option<ServiceLease> {
        self.lease_state.try_acquire().then(|| ServiceLease {
            name: self.name.clone(),
            service_id: self.id,
            generation: self.generation,
            scope_id: self.owner_id,
            owner: self.owner_activation,
            state: Arc::clone(&self.lease_state),
        })
    }

    pub(crate) fn retire(&self) {
        self.lease_state.retire();
    }
}
