//! The restricted service view given to one plugin activation.
//!
//! A [`PluginContext`] is not a kernel handle. It is bound to exactly one
//! `(plugin, owner, scope, generation, effect group)` activation, and it can
//! only resolve services that the plugin descriptor declared as required or
//! optional. An undeclared name fails with
//! [`KernelErrorCode::UndeclaredService`](crate::KernelErrorCode::UndeclaredService)
//! before the scope registry is consulted.
//!
//! Registrations made through the context are staged. They belong to the
//! activation's [`EffectGroup`] and are published atomically only after the
//! plugin's load future succeeds. A failed load therefore leaves no public
//! service behind.

use std::any::TypeId;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::effect::{Effect, EffectGroup};
use crate::error::KernelError;
use crate::id::{Generation, OwnerId, PluginId, ScopeId};
use crate::plugin::ServiceDeclaration;
use crate::scope::Scope;
use crate::service::{LeasedService, ServiceEntry, ServiceHandle, ServiceKey};

pub(crate) type StagedServices = Mutex<Vec<Arc<ServiceEntry>>>;

/// The service access view bound to one plugin activation.
///
/// # Ownership
///
/// The context owns handles to the activation's scope and effect group but not
/// the kernel. It cannot mount, unload or enumerate plugins, and it cannot
/// reach arbitrary scopes.
///
/// # Revocation
///
/// Every registration made with [`PluginContext::register`] adds a
/// reversible effect to [`PluginContext::effect_group`]. If the load fails,
/// the kernel revokes and drains that group; later resolution no longer finds
/// the staged services because they were never published. After activation,
/// unloading revokes the same group.
///
/// # Drop
///
/// Dropping the context does not drop the effect group, because the kernel
/// holds another handle to it and owns the activation lifecycle. Dropping the
/// last effect-group handle still performs synchronous revoke.
pub struct PluginContext {
    plugin: PluginId,
    owner: OwnerId,
    generation: Generation,
    scope: Scope,
    effects: EffectGroup,
    staged: Arc<StagedServices>,
    declared: Vec<ServiceDeclaration>,
}

impl PluginContext {
    pub(crate) fn new(
        plugin: PluginId,
        owner: OwnerId,
        generation: Generation,
        scope: Scope,
        effects: EffectGroup,
        staged: Arc<StagedServices>,
        declared: Vec<ServiceDeclaration>,
    ) -> Self {
        Self {
            plugin,
            owner,
            generation,
            scope,
            effects,
            staged,
            declared,
        }
    }

    /// Returns the plugin identity this context belongs to.
    pub const fn plugin_id(&self) -> PluginId {
        self.plugin
    }

    /// Returns the activation owner recorded on new registrations.
    pub const fn owner_id(&self) -> OwnerId {
        self.owner
    }

    /// Returns the scope that will own published registrations.
    pub fn scope_id(&self) -> ScopeId {
        self.scope.id()
    }

    /// Returns the generation that will own published registrations.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the effect group that owns every registration made here.
    ///
    /// A plugin may add its own reversible cleanup effects to the same group
    /// through this reference. The group rejects new effects once revoke has
    /// begun.
    pub const fn effect_group(&self) -> &EffectGroup {
        &self.effects
    }

    /// Resolves a declared service and acquires a lease for the caller.
    ///
    /// Only services declared as required or optional in the plugin
    /// descriptor can be resolved. Resolution of anything else fails with
    /// [`KernelErrorCode::UndeclaredService`](crate::KernelErrorCode::UndeclaredService)
    /// even if the service exists in the scope. A declared service that is not
    /// currently registered fails with
    /// [`KernelErrorCode::ServiceNotFound`](crate::KernelErrorCode::ServiceNotFound);
    /// this slice does not wait for it to appear.
    ///
    /// The returned lease must be kept for as long as the plugin uses the
    /// service value. Dropping it releases the lease; dropping the handle
    /// alone does not.
    pub fn resolve<T>(&self, key: ServiceKey<T>) -> Result<LeasedService<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        if !self.is_declared(key) {
            return Err(KernelError::undeclared_service(
                self.plugin,
                key.name(),
                self.scope.id(),
            ));
        }
        self.scope.resolve_leased(key)
    }

    /// Stages one service registration for this activation.
    ///
    /// The value is recorded in the activation's effect group immediately.
    /// It becomes visible to other plugins only when the kernel publishes the
    /// staged set after a successful load. Registering the same name twice in
    /// one activation fails with
    /// [`KernelErrorCode::DuplicateService`](crate::KernelErrorCode::DuplicateService);
    /// conflicts with another active plugin are detected atomically at
    /// publication time.
    ///
    /// The returned handle is a snapshot of the staged value. It remains valid
    /// after a failed load, because handles own their value, but it never
    /// makes the value visible in the scope.
    pub fn register<T>(
        &self,
        key: ServiceKey<T>,
        value: Arc<T>,
    ) -> Result<ServiceHandle<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let mut staged = lock(&self.staged);
        if staged.iter().any(|entry| entry.name == key.name()) {
            return Err(KernelError::duplicate_service(
                key.name(),
                self.scope.id(),
                self.scope.id(),
            ));
        }

        let entry = self
            .scope
            .stage_service(key, value, self.owner, self.generation)?;
        let handle = entry.handle::<T>()?;

        let scope = self.scope.clone();
        let name = entry.name;
        let service_id = entry.id;
        let lease_state = Arc::clone(&entry.lease_state);
        let effect = Effect::new(
            key.name(),
            move || {
                let _removed = scope.remove_registration(name, service_id);
            },
            move || {
                Box::pin(async move {
                    lease_state.wait().await;
                    Ok(())
                })
            },
        );
        self.effects.add(effect)?;
        staged.push(entry);

        Ok(handle)
    }

    fn is_declared<T>(&self, key: ServiceKey<T>) -> bool
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.declared.iter().any(|declaration| {
            declaration.name() == key.name() && declaration.type_id() == TypeId::of::<T>()
        })
    }
}

impl std::fmt::Debug for PluginContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginContext")
            .field("plugin", &self.plugin)
            .field("owner", &self.owner)
            .field("scope", &self.scope.id())
            .field("generation", &self.generation)
            .field("declared", &self.declared.len())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
