//! Typed service keys, resolved service handles and the erased registry entry
//! shared with the scope implementation.

use std::any::{type_name, Any, TypeId};
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::{Arc, Weak};

use crate::error::KernelError;
use crate::id::{Generation, ScopeId, ServiceId};
use crate::scope::ScopeState;

/// A type-safe key for registering and resolving one service.
///
/// A key has two identities:
///
/// - a stable service name (`&'static str`, used for duplicate detection,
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
/// The key is `Copy`, is not tied to a scope or registry, and does not carry
/// a value by itself.
pub struct ServiceKey<T: ?Sized + Send + Sync + 'static> {
    name: &'static str,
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
            name,
            marker: PhantomData,
        }
    }

    /// Returns the stable service name used for registry lookups and
    /// diagnostics.
    pub const fn name(&self) -> &'static str {
        self.name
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

impl<T: ?Sized + Send + Sync + 'static> Copy for ServiceKey<T> {}

impl<T: ?Sized + Send + Sync + 'static> Clone for ServiceKey<T> {
    fn clone(&self) -> Self {
        *self
    }
}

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
/// owning [`ScopeId`]. This is the intentional boundary for this slice: there
/// is no lease, drain or generation wait, so the snapshot is the complete
/// post-resolution guarantee.
///
/// Handles are cheap to clone and may be sent to other threads. They do not
/// keep a lock and do not need to be returned to the scope.
pub struct ServiceHandle<T: ?Sized + Send + Sync + 'static> {
    name: &'static str,
    service_id: ServiceId,
    generation: Generation,
    scope_id: ScopeId,
    value: Arc<T>,
}

impl<T: ?Sized + Send + Sync + 'static> ServiceHandle<T> {
    /// Returns the stable name of the service.
    pub const fn name(&self) -> &'static str {
        self.name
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
            name: self.name,
            service_id: self.service_id,
            generation: self.generation,
            scope_id: self.scope_id,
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
            .finish_non_exhaustive()
    }
}

pub(crate) struct ServiceEntry {
    pub(crate) id: ServiceId,
    pub(crate) name: &'static str,
    pub(crate) type_id: TypeId,
    pub(crate) type_name: &'static str,
    pub(crate) value: Arc<dyn Any + Send + Sync>,
    pub(crate) owner: Weak<ScopeState>,
    pub(crate) owner_id: ScopeId,
    pub(crate) generation: Generation,
}

impl ServiceEntry {
    pub(crate) fn new<T>(
        name: &'static str,
        value: Arc<T>,
        owner: Weak<ScopeState>,
        owner_id: ScopeId,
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
            generation: Generation::allocate(),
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
            name: self.name,
            service_id: self.id,
            generation: self.generation,
            scope_id: self.owner_id,
            value,
        })
    }
}
