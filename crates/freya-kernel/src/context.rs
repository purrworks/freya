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
//!
//! # Private and provided services
//!
//! Every activation owns a private child scope of the kernel's shared provider
//! scope. [`PluginContext::register_private`] stages a service in that child
//! scope, so two plugins may register the same private name without conflict
//! and no other plugin can resolve it. [`PluginContext::register`] publishes a
//! service: the name and Rust type must be declared in
//! [`PluginDescriptor::provides`](crate::PluginDescriptor::provides), and the
//! registration is staged for the shared provider scope so other plugins can
//! resolve it.

use std::any::TypeId;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::effect::{Effect, EffectGroup};
use crate::error::KernelError;
use crate::id::{Generation, OwnerId, PluginId, ScopeId};
use crate::plugin::ServiceDeclaration;
use crate::scope::Scope;
use crate::service::{LeasedService, ServiceEntry, ServiceHandle, ServiceKey};

/// The two staged registration sets of one activation.
pub(crate) struct StagedServices {
    pub(crate) provides: Mutex<Vec<Arc<ServiceEntry>>>,
    pub(crate) private: Mutex<Vec<Arc<ServiceEntry>>>,
}

impl StagedServices {
    pub(crate) fn new() -> Self {
        Self {
            provides: Mutex::new(Vec::new()),
            private: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn take(&self) -> (Vec<Arc<ServiceEntry>>, Vec<Arc<ServiceEntry>>) {
        (
            std::mem::take(&mut *lock(&self.provides)),
            std::mem::take(&mut *lock(&self.private)),
        )
    }
}

/// The service access view bound to one plugin activation.
///
/// # Ownership
///
/// The context owns handles to the activation's private scope, the shared
/// provider scope and the effect group, but not the kernel. It cannot mount,
/// unload or enumerate plugins, and it cannot reach arbitrary scopes.
///
/// # Resolution
///
/// Resolution checks the activation's private scope first and then the shared
/// provider scope through [`ScopeVisibility::Inherit`](crate::ScopeVisibility::Inherit).
/// It still requires a matching required or optional injection declaration in
/// the plugin descriptor, including for the activation's own private
/// services.
///
/// # Revocation
///
/// Every registration made with [`PluginContext::register`] or
/// [`PluginContext::register_private`] adds a reversible effect to
/// [`PluginContext::effect_group`]. If the load fails, the kernel revokes and
/// drains that group; later resolution no longer finds the staged services
/// because they were never published. After activation, unloading revokes the
/// same group and closes the private scope.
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
    provider: Scope,
    effects: EffectGroup,
    staged: Arc<StagedServices>,
    declared: Vec<ServiceDeclaration>,
    provides: Vec<ServiceDeclaration>,
}

impl PluginContext {
    #[expect(
        clippy::too_many_arguments,
        reason = "the constructor binds the fixed activation identity and its three service scopes"
    )]
    pub(crate) fn new(
        plugin: PluginId,
        owner: OwnerId,
        generation: Generation,
        scope: Scope,
        provider: Scope,
        effects: EffectGroup,
        staged: Arc<StagedServices>,
        declared: Vec<ServiceDeclaration>,
        provides: Vec<ServiceDeclaration>,
    ) -> Self {
        Self {
            plugin,
            owner,
            generation,
            scope,
            provider,
            effects,
            staged,
            declared,
            provides,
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

    /// Returns the activation's private child scope.
    ///
    /// Private registrations are published there, and it is the scope this
    /// context resolves from. It inherits the shared provider scope, so
    /// resolution still sees services other plugins provided.
    pub fn scope_id(&self) -> ScopeId {
        self.scope.id()
    }

    /// Returns the shared provider scope that receives declared services.
    pub fn provider_scope_id(&self) -> ScopeId {
        self.provider.id()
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
    /// Resolution checks the activation's private scope first, then the shared
    /// provider scope. The returned lease must be kept for as long as the
    /// plugin uses the service value. Dropping it releases the lease; dropping
    /// the handle alone does not.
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

    /// Stages one declared service for the shared provider scope.
    ///
    /// The registration must match a [`ServiceDeclaration`] in the plugin
    /// descriptor's `provides` list, by both service name and Rust type. An
    /// undeclared publication fails with
    /// [`KernelErrorCode::ProvideNotDeclared`](crate::KernelErrorCode::ProvideNotDeclared)
    /// and the kernel rolls the whole activation back.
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
        if !self.is_provided(key) {
            return Err(KernelError::provide_not_declared(
                self.plugin,
                key.name(),
                self.provider.id(),
            ));
        }
        self.stage(&self.provider, &self.staged.provides, key, value)
    }

    /// Stages one service for the activation's private scope.
    ///
    /// A private service is visible only to this activation's context and to
    /// code holding the private scope. It does not need a `provides`
    /// declaration, and two plugins may each register the same private name.
    /// The declaration check in [`PluginContext::resolve`] still applies: this
    /// activation can only resolve the name if the descriptor also declares it
    /// as a required or optional injection.
    ///
    /// Publication and rollback follow the same rules as
    /// [`PluginContext::register`]: the private set is published with the rest
    /// of the activation and is retired when the activation unloads.
    pub fn register_private<T>(
        &self,
        key: ServiceKey<T>,
        value: Arc<T>,
    ) -> Result<ServiceHandle<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.stage(&self.scope, &self.staged.private, key, value)
    }

    fn stage<T>(
        &self,
        scope: &Scope,
        staged: &Mutex<Vec<Arc<ServiceEntry>>>,
        key: ServiceKey<T>,
        value: Arc<T>,
    ) -> Result<ServiceHandle<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        if self.staged_name(key.name()) {
            return Err(KernelError::duplicate_service(
                key.name(),
                scope.id(),
                scope.id(),
            ));
        }

        let entry = scope.stage_service(key, value, self.owner, self.generation)?;
        let handle = entry.handle::<T>()?;

        let target = scope.clone();
        let name = entry.name;
        let service_id = entry.id;
        let wait_state = Arc::clone(&entry.lease_state);
        let effect = Effect::with_lease(
            key.name(),
            Arc::clone(&entry.lease_state),
            move || {
                let _removed = target.remove_registration(name, service_id);
            },
            move || {
                Box::pin(async move {
                    wait_state.wait().await;
                    Ok(())
                })
            },
        );
        self.effects.add(effect)?;
        lock(staged).push(entry);

        Ok(handle)
    }

    fn staged_name(&self, name: &'static str) -> bool {
        lock(&self.staged.provides)
            .iter()
            .chain(lock(&self.staged.private).iter())
            .any(|entry| entry.name == name)
    }

    fn is_declared<T>(&self, key: ServiceKey<T>) -> bool
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.declared.iter().any(|declaration| {
            declaration.name() == key.name() && declaration.type_id() == TypeId::of::<T>()
        })
    }

    fn is_provided<T>(&self, key: ServiceKey<T>) -> bool
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.provides.iter().any(|declaration| {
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
            .field("provider", &self.provider.id())
            .field("generation", &self.generation)
            .field("declared", &self.declared.len())
            .field("provides", &self.provides.len())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
