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
//! Every activation owns a private child scope of its target provider scope.
//! [`PluginContext::register_private`] stages a service in that child scope, so
//! two plugins may register the same private name without conflict and no
//! other plugin can resolve it. [`PluginContext::register`] publishes a
//! service: the name and Rust type must be declared in
//! [`PluginDescriptor::provides`](crate::PluginDescriptor::provides), and the
//! registration is staged for the target provider scope so plugins that can
//! see that scope can resolve it.

use std::any::TypeId;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::effect::{Effect, EffectGroup};
use crate::error::KernelError;
use crate::event::{
    Emitter, EventEnvelope, EventHandlerContext, EventKey, EventRegistry, EventReport,
    EventSubscription, HandlerLiveness, InterceptHandlerFuture, NotifyHandlerFuture,
    SubscriptionScope, TransformHandlerFuture,
};
use crate::id::{Generation, OwnerId, PluginId, ScopeId};
use crate::lifecycle::{ActivationHandle, ActivationToken};
use crate::plugin::ServiceDeclaration;
use crate::scope::Scope;
use crate::service::{LeasedService, ServiceEntry, ServiceHandle, ServiceKey};

/// The staged registration sets of one activation.
///
/// Services and event subscriptions are staged for the same reason: a
/// registration made during `Plugin::load` must be revocable before it is
/// visible. The sets are taken together at commit time so publication is one
/// transaction.
pub(crate) struct StagedRegistrations {
    pub(crate) provides: Mutex<Vec<Arc<ServiceEntry>>>,
    pub(crate) private: Mutex<Vec<Arc<ServiceEntry>>>,
    pub(crate) events: Mutex<Vec<EventSubscription>>,
}

impl StagedRegistrations {
    pub(crate) fn new() -> Self {
        Self {
            provides: Mutex::new(Vec::new()),
            private: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn take(
        &self,
    ) -> (
        Vec<Arc<ServiceEntry>>,
        Vec<Arc<ServiceEntry>>,
        Vec<EventSubscription>,
    ) {
        (
            std::mem::take(&mut *lock(&self.provides)),
            std::mem::take(&mut *lock(&self.private)),
            std::mem::take(&mut *lock(&self.events)),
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
/// Resolution checks the activation's private scope first and then the target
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
    staged: Arc<StagedRegistrations>,
    declared: Vec<ServiceDeclaration>,
    provides: Vec<ServiceDeclaration>,
    token: Arc<ActivationToken>,
    events: Arc<EventRegistry>,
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
        staged: Arc<StagedRegistrations>,
        declared: Vec<ServiceDeclaration>,
        provides: Vec<ServiceDeclaration>,
        token: Arc<ActivationToken>,
        events: Arc<EventRegistry>,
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
            token,
            events,
        }
    }

    /// Returns the plugin identity this context belongs to.
    pub fn plugin_id(&self) -> PluginId {
        self.plugin.clone()
    }

    /// Returns the activation owner recorded on new registrations.
    pub const fn owner_id(&self) -> OwnerId {
        self.owner
    }

    /// Returns the activation's private child scope.
    ///
    /// Private registrations are published there, and it is the scope this
    /// context resolves from. It inherits the target provider scope, so
    /// resolution still sees services other plugins provided.
    pub fn scope_id(&self) -> ScopeId {
        self.scope.id()
    }

    /// Returns the target provider scope that receives declared services.
    pub fn provider_scope_id(&self) -> ScopeId {
        self.provider.id()
    }

    /// Returns the generation that will own published registrations.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns a cloneable view of this activation's commit and revoke state.
    ///
    /// The handle may outlive `Plugin::load`. A plugin uses it to keep its own
    /// projections, such as a dynamic tool listing, invisible until the kernel
    /// has committed the staged registrations, and to hide them again when the
    /// activation is revoked.
    pub fn activation(&self) -> ActivationHandle {
        ActivationHandle::new(Arc::clone(&self.token))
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
    /// [`KernelErrorCode::ServiceNotFound`](crate::KernelErrorCode::ServiceNotFound).
    /// Only required injections gate activation; the context itself never
    /// waits, because it only exists while the activation is loading.
    ///
    /// Resolution checks the activation's private scope first, then the shared
    /// provider scope. The returned lease must be kept for as long as the
    /// plugin uses the service value. Dropping it releases the lease; dropping
    /// the handle alone does not.
    pub fn resolve<T>(&self, key: ServiceKey<T>) -> Result<LeasedService<T>, KernelError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        if !self.is_declared(&key) {
            return Err(KernelError::undeclared_service(
                self.plugin.clone(),
                key.name(),
                self.scope.id(),
            ));
        }
        self.scope.resolve_leased(key)
    }

    /// Stages one declared service for the target provider scope.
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
        if !self.is_provided(&key) {
            return Err(KernelError::provide_not_declared(
                self.plugin.clone(),
                key.name(),
                self.provider.id(),
            ));
        }
        let provider = self.provider.clone();
        self.stage(&provider, &self.staged.provides, key, value)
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
        let scope = self.scope.clone();
        self.stage(&scope, &self.staged.private, key, value)
    }

    /// Subscribes a notify handler to `key`.
    ///
    /// During `Plugin::load` the subscription is staged with the rest of the
    /// activation: it is owned by the activation's effect group, so a failed
    /// load leaves no subscription behind, and it receives no events until the
    /// commit publishes it. After the activation is `ACTIVE` a new
    /// subscription is published immediately and still belongs to the same
    /// effect group, so unloading revokes it.
    ///
    /// The subscription listens to the activation's private scope by default.
    /// Use [`PluginContext::subscribe_notify_in`] for an explicit target.
    pub fn subscribe_notify<T, F>(
        &self,
        key: EventKey<T>,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> NotifyHandlerFuture + Send + Sync + 'static,
    {
        self.subscribe_notify_in(key, SubscriptionScope::Exact(self.scope.id()), handler)
    }

    /// Subscribes a notify handler with an explicit subscription scope.
    pub fn subscribe_notify_in<T, F>(
        &self,
        key: EventKey<T>,
        target: SubscriptionScope,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> NotifyHandlerFuture + Send + Sync + 'static,
    {
        let scope = self.subscription_scope(target)?;
        let published = self.token.is_published();
        self.track_subscription(published, || {
            self.events.subscribe_notify(
                key,
                &scope,
                target,
                Some(self.owner),
                Some(self.generation),
                published,
                self.handler_liveness(),
                handler,
            )
        })
    }

    /// Subscribes a transform handler to `key`.
    pub fn subscribe_transform<T, F>(
        &self,
        key: EventKey<T>,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> TransformHandlerFuture<T>
            + Send
            + Sync
            + 'static,
    {
        self.subscribe_transform_in(key, SubscriptionScope::Exact(self.scope.id()), handler)
    }

    /// Subscribes a transform handler with an explicit subscription scope.
    pub fn subscribe_transform_in<T, F>(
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
        let scope = self.subscription_scope(target)?;
        let published = self.token.is_published();
        self.track_subscription(published, || {
            self.events.subscribe_transform(
                key,
                &scope,
                target,
                Some(self.owner),
                Some(self.generation),
                published,
                self.handler_liveness(),
                handler,
            )
        })
    }

    /// Subscribes an intercept handler to `key`.
    pub fn subscribe_intercept<T, F>(
        &self,
        key: EventKey<T>,
        handler: F,
    ) -> Result<EventSubscription, KernelError>
    where
        T: Send + Sync + 'static,
        F: Fn(EventEnvelope<T>, EventHandlerContext) -> InterceptHandlerFuture<T>
            + Send
            + Sync
            + 'static,
    {
        self.subscribe_intercept_in(key, SubscriptionScope::Exact(self.scope.id()), handler)
    }

    /// Subscribes an intercept handler with an explicit subscription scope.
    pub fn subscribe_intercept_in<T, F>(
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
        let scope = self.subscription_scope(target)?;
        let published = self.token.is_published();
        self.track_subscription(published, || {
            self.events.subscribe_intercept(
                key,
                &scope,
                target,
                Some(self.owner),
                Some(self.generation),
                published,
                self.handler_liveness(),
                handler,
            )
        })
    }

    /// Emits an event in the activation's private scope.
    ///
    /// The emitter identity is the activation owner and generation, so a
    /// retired context cannot impersonate a live one. Emitting from a context
    /// whose activation has been revoked fails with
    /// [`KernelErrorCode::StaleGeneration`](crate::KernelErrorCode::StaleGeneration).
    pub async fn emit<T: Send + Sync + 'static>(
        &self,
        key: EventKey<T>,
        payload: Arc<T>,
    ) -> Result<EventReport<T>, KernelError> {
        self.emit_in(self.scope.clone(), key, payload).await
    }

    /// Emits an event in another live scope of the same tree.
    ///
    /// The target must be a live scope; a closed or foreign identity fails
    /// without dispatching anything.
    pub async fn emit_to<T: Send + Sync + 'static>(
        &self,
        target: ScopeId,
        key: EventKey<T>,
        payload: Arc<T>,
    ) -> Result<EventReport<T>, KernelError> {
        let scope = self.provider.find_scope(target)?;
        self.emit_in(scope, key, payload).await
    }

    async fn emit_in<T: Send + Sync + 'static>(
        &self,
        scope: Scope,
        key: EventKey<T>,
        payload: Arc<T>,
    ) -> Result<EventReport<T>, KernelError> {
        self.ensure_live()?;
        let emitter = Emitter::activation(scope, &self.token);
        self.events
            .dispatch(key, emitter, payload, None, None)
            .await
    }

    fn handler_liveness(&self) -> HandlerLiveness {
        HandlerLiveness::Activation {
            token: Arc::clone(&self.token),
            effects: self.effects.clone(),
            plugin: self.plugin.clone(),
        }
    }

    fn subscription_scope(&self, target: SubscriptionScope) -> Result<Scope, KernelError> {
        let scope = match target.anchor() {
            id if id == self.scope.id() => self.scope.clone(),
            id => self.provider.find_scope(id)?,
        };
        Ok(scope)
    }

    fn track_subscription<F>(
        &self,
        published: bool,
        register: F,
    ) -> Result<EventSubscription, KernelError>
    where
        F: FnOnce() -> Result<EventSubscription, KernelError>,
    {
        self.ensure_not_revoked()?;
        let subscription = register()?;
        let registration = Arc::clone(subscription.registration());
        let registry = Arc::clone(&self.events);
        let wait = registration.lease_wait();
        let revoke_registration = Arc::clone(&registration);
        if let Err(error) = self.effects.add(Effect::with_lease(
            "event subscription",
            Arc::clone(registration.lease_state()),
            move || registry.close(&revoke_registration),
            move || {
                Box::pin(async move {
                    wait.await;
                    Ok(())
                })
            },
        )) {
            subscription.close();
            return Err(error);
        }
        if !published {
            lock(&self.staged.events).push(subscription.clone());
        }
        Ok(subscription)
    }

    fn ensure_live(&self) -> Result<(), KernelError> {
        if self.token.is_live() {
            Ok(())
        } else {
            Err(KernelError::stale_generation(
                self.plugin.clone(),
                self.owner,
                self.generation,
            ))
        }
    }

    fn ensure_not_revoked(&self) -> Result<(), KernelError> {
        if self.token.is_revoked() {
            Err(KernelError::stale_generation(
                self.plugin.clone(),
                self.owner,
                self.generation,
            ))
        } else {
            Ok(())
        }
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
        let name = entry.name.clone();
        let service_id = entry.id;
        let wait_state = Arc::clone(&entry.lease_state);
        let effect = Effect::with_lease(
            name.clone(),
            Arc::clone(&entry.lease_state),
            move || {
                let _removed = target.remove_registration(&name, service_id);
            },
            move || {
                Box::pin(async move {
                    wait_state.wait().await;
                    Ok(())
                })
            },
        );
        self.effects.add(effect)?;

        if self.token.is_published() {
            // An activation that is already ACTIVE publishes a dynamic
            // registration immediately; staging it would make it invisible
            // forever because no later commit revisits the set.
            scope.publish_staged(&[Arc::clone(&entry)], &[])?;
        } else {
            lock(staged).push(entry);
        }

        Ok(handle)
    }

    fn staged_name(&self, name: &str) -> bool {
        lock(&self.staged.provides)
            .iter()
            .chain(lock(&self.staged.private).iter())
            .any(|entry| entry.name.as_str() == name)
    }

    fn is_declared<T>(&self, key: &ServiceKey<T>) -> bool
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.declared.iter().any(|declaration| {
            declaration.name() == key.name() && declaration.type_id() == TypeId::of::<T>()
        })
    }

    fn is_provided<T>(&self, key: &ServiceKey<T>) -> bool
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
