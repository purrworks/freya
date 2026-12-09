//! The minimal kernel supervisor.
//!
//! The supervisor owns the kernel registry scope and one record per plugin. It
//! serializes state-changing commits with a short mutex, but never holds that
//! mutex across [`Plugin::load`](crate::Plugin::load), the stop hook or effect
//! drain. Load futures run outside the commit lock and publish their staged
//! registrations through one atomic scope operation.
//!
//! # Scope layout
//!
//! All mounted plugins are bound to the kernel's registry scope. A plugin
//! still gets its own activation owner, generation, staged registry and effect
//! group, which are the transactional and revocation units. Service names are
//! unique in that scope, so two active plugins cannot silently provide the
//! same service. Per-plugin child scopes, inherited dependency scopes and
//! cross-scope bridges are outside this slice.
//!
//! # Dependencies
//!
//! A mount checks every required injection against the registry scope before
//! loading and again before publication. A missing required service fails the
//! mount with
//! [`KernelErrorCode::DependencyUnavailable`](crate::KernelErrorCode::DependencyUnavailable).
//! Optional injections may be absent. This slice does not schedule PENDING
//! plugins, wait for services to appear or wake dependents after a provider
//! change; those behaviours belong to the dependency stage that follows.
//!
//! # Reload
//!
//! A reload loads a new plugin instance and generation while the old
//! generation remains active. Publication atomically retires the old
//! activation's registrations and inserts the new staged set. Existing handles
//! and leases keep the old values; the reload then revokes and drains the old
//! effect group, so the old generation is released only after its leases are
//! gone. If the new load or publication fails, the old generation stays
//! active.
//!
//! # Drain deadlines
//!
//! This kernel has no executor and no timer. It awaits effect drain but does
//! not impose a timeout. Forcing cancellation after a deadline and translating
//! the failure into a host error is the responsibility of the supervisor layer
//! above the kernel.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::effect::{DrainReport, EffectGroup};
use crate::error::KernelError;
use crate::id::{Generation, OwnerId, PluginId};
use crate::lifecycle::{self, Activation, PluginState};
use crate::plugin::{Plugin, PluginDescriptor, PluginVersion};
use crate::scope::Scope;
use crate::service::{LeasedService, ServiceHandle, ServiceKey};

/// The kernel supervisor.
///
/// Cloning a kernel shares the same registry and plugin records. All
/// state-changing operations commit serially through the same supervisor
/// state; a clone is a handle, not a second kernel.
///
/// # Drop
///
/// Dropping the last kernel handle revokes every remaining effect group
/// synchronously and closes the registry scope so no service stays silently
/// visible. `Drop` cannot await, so stop hooks and asynchronous drain are not
/// run on this path. Hosts that need those phases must unload plugins through
/// [`Kernel::unload`] before dropping the kernel.
pub struct Kernel {
    inner: Arc<KernelInner>,
}

impl Kernel {
    /// Creates a kernel with an empty root registry scope.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(KernelInner {
                scope: Scope::new_root(),
                commit: Mutex::new(()),
                plugins: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    /// Returns the kernel registry scope.
    ///
    /// The scope is the public, observable service set. Hosts use it to
    /// resolve published services and to verify that a failed load left no
    /// registration behind. It does not expose plugin records, effect groups
    /// or load futures.
    pub fn scope(&self) -> &Scope {
        &self.inner.scope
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

    /// Returns the current lifecycle state for `plugin`.
    pub fn plugin_state(&self, plugin: PluginId) -> Option<PluginState> {
        lock(&self.inner.plugins)
            .get(&plugin)
            .map(|record| record.state)
    }

    /// Returns a value snapshot of the current plugin activation.
    pub fn plugin_handle(&self, plugin: PluginId) -> Option<PluginHandle> {
        lock(&self.inner.plugins)
            .get(&plugin)
            .map(PluginRecord::handle)
    }

    /// Mounts one plugin asynchronously.
    ///
    /// The duplicate check and the `PENDING -> LOADING` transition commit
    /// before the load future starts. Required dependencies are checked before
    /// load and again before publication. The load runs outside the commit
    /// lock; its registrations remain staged until the whole set can be
    /// published atomically.
    ///
    /// A duplicate [`PluginId`] fails with
    /// [`KernelErrorCode::DuplicatePlugin`](crate::KernelErrorCode::DuplicatePlugin).
    /// A missing required dependency fails with
    /// [`KernelErrorCode::DependencyUnavailable`](crate::KernelErrorCode::DependencyUnavailable)
    /// and leaves the record `FAILED`. A load or publication failure rolls the
    /// staged effects back, leaves no public service behind and returns
    /// [`KernelErrorCode::PluginLoadFailed`](crate::KernelErrorCode::PluginLoadFailed)
    /// with the original source error.
    pub async fn mount(&self, plugin: Box<dyn Plugin>) -> Result<PluginHandle, KernelError> {
        let descriptor = plugin.descriptor().clone();
        let plugin_id = descriptor.id();
        let generation = Generation::allocate();

        {
            let _commit = lock(&self.inner.commit);
            let mut plugins = lock(&self.inner.plugins);
            if plugins.contains_key(&plugin_id) {
                return Err(KernelError::duplicate_plugin(plugin_id));
            }

            let mut state = PluginState::Pending;
            state.transition_to(PluginState::Loading, plugin_id)?;
            plugins.insert(
                plugin_id,
                PluginRecord {
                    descriptor: descriptor.clone(),
                    state,
                    generation,
                    owner: None,
                    plugin: None,
                    effects: None,
                },
            );
        }

        if let Err(error) = self.ensure_dependencies(&descriptor, None) {
            self.fail_loading(plugin_id, generation);
            return Err(error);
        }

        let activation =
            match lifecycle::activate(plugin, &descriptor, &self.inner.scope, generation).await {
                Ok(activation) => activation,
                Err(error) => {
                    self.fail_loading(plugin_id, generation);
                    return Err(error);
                }
            };

        match self.commit_mount(&descriptor, activation) {
            Ok(handle) => Ok(handle),
            Err((error, effects)) => {
                let error = lifecycle::rollback(&effects, error).await;
                Err(error)
            }
        }
    }

    /// Unloads one plugin asynchronously.
    ///
    /// Unload revokes the plugin's registrations synchronously, calls the
    /// optional stop hook, drains every effect and then removes the record.
    /// A cleanup failure is reported in the returned [`UnloadOutcome`]; it
    /// does not prevent the record from being removed.
    ///
    /// Unloading an absent or already disposed plugin is idempotent and
    /// returns `Ok(None)`. Unloading a plugin while it is still `PENDING` or
    /// `LOADING` is an invalid transition and returns
    /// [`KernelErrorCode::InvalidStateTransition`](crate::KernelErrorCode::InvalidStateTransition).
    pub async fn unload(&self, plugin: PluginId) -> Result<Option<UnloadOutcome>, KernelError> {
        let taken = {
            let _commit = lock(&self.inner.commit);
            let mut plugins = lock(&self.inner.plugins);
            let record = match plugins.get_mut(&plugin) {
                Some(record) => record,
                None => return Ok(None),
            };

            match record.state {
                PluginState::Pending | PluginState::Loading => {
                    return Err(KernelError::invalid_state_transition(
                        plugin,
                        record.state,
                        PluginState::Unloading,
                    ));
                }
                PluginState::Unloading | PluginState::Disposed => return Ok(None),
                PluginState::Active | PluginState::Failed => {}
            }

            let mut state = record.state;
            state.transition_to(PluginState::Unloading, plugin)?;
            record.state = state;
            (
                record.generation,
                record.effects.take(),
                record.plugin.take(),
            )
        };

        let (generation, effects, plugin_instance) = taken;
        if let Some(effects) = &effects {
            effects.revoke();
        }

        let mut plugin_instance = plugin_instance;
        let mut stop_failure = None;
        if let Some(instance) = plugin_instance.as_mut() {
            if let Err(error) = instance.stop().await {
                stop_failure = Some(error);
            }
        }

        let mut report = match effects {
            Some(effects) => Some(effects.drain().await),
            None => None,
        };

        if let (Some(report), Some(stop_failure)) = (report.as_mut(), stop_failure) {
            report.push_failure(stop_failure);
        }

        {
            let _commit = lock(&self.inner.commit);
            let mut plugins = lock(&self.inner.plugins);
            let removable = plugins
                .get(&plugin)
                .map(|record| record.state == PluginState::Unloading)
                .unwrap_or(false);
            if removable {
                if let Some(record) = plugins.get_mut(&plugin) {
                    let _disposed = record.state.transition_to(PluginState::Disposed, plugin);
                }
                let _removed = plugins.remove(&plugin);
            }
        }

        Ok(Some(UnloadOutcome {
            plugin,
            generation,
            report,
        }))
    }

    /// Reloads one plugin asynchronously from a fresh instance.
    ///
    /// The new generation is loaded while the old generation remains active.
    /// Publication atomically retires the old activation's registrations and
    /// inserts the new staged set, so there is no window in which both
    /// generations are visible. The call then revokes and drains the old
    /// effect group; it does not complete until every old lease has been
    /// released. New resolutions observe the new generation as soon as
    /// publication commits, before the old drain completes.
    ///
    /// Existing handles and leases remain valid; they keep the old value and
    /// old generation. A load or publication failure leaves the old
    /// generation active and returns
    /// [`KernelErrorCode::PluginLoadFailed`](crate::KernelErrorCode::PluginLoadFailed).
    /// Reloading a plugin that is not active returns
    /// [`KernelErrorCode::InvalidStateTransition`](crate::KernelErrorCode::InvalidStateTransition).
    pub async fn reload(&self, plugin: Box<dyn Plugin>) -> Result<ReloadOutcome, KernelError> {
        let descriptor = plugin.descriptor().clone();
        let plugin_id = descriptor.id();
        let (old_generation, old_owner) = {
            let _commit = lock(&self.inner.commit);
            let plugins = lock(&self.inner.plugins);
            match plugins.get(&plugin_id) {
                Some(record) if record.state == PluginState::Active => match record.owner {
                    Some(owner) => (record.generation, owner),
                    None => {
                        return Err(KernelError::internal_state(
                            "an active plugin record has no activation owner",
                        ));
                    }
                },
                Some(record) => {
                    return Err(KernelError::invalid_state_transition(
                        plugin_id,
                        record.state,
                        PluginState::Loading,
                    ));
                }
                None => {
                    return Err(KernelError::invalid_state_transition(
                        plugin_id,
                        PluginState::Disposed,
                        PluginState::Loading,
                    ));
                }
            }
        };

        self.ensure_dependencies(&descriptor, Some(old_owner))?;

        let generation = Generation::allocate();
        let activation =
            lifecycle::activate(plugin, &descriptor, &self.inner.scope, generation).await?;

        let committed = self.commit_reload(
            plugin_id,
            old_generation,
            old_owner,
            &descriptor,
            activation,
        );
        let (handle, old_effects, old_plugin) = match committed {
            Ok(committed) => committed,
            Err((error, effects)) => {
                let error = lifecycle::rollback(&effects, error).await;
                return Err(error);
            }
        };

        old_effects.revoke();
        let mut old_plugin = old_plugin;
        let mut stop_failure = None;
        if let Some(instance) = old_plugin.as_mut() {
            if let Err(error) = instance.stop().await {
                stop_failure = Some(error);
            }
        }
        let mut previous_drain = old_effects.drain().await;
        if let Some(stop_failure) = stop_failure {
            previous_drain.push_failure(stop_failure);
        }

        Ok(ReloadOutcome {
            handle,
            previous_generation: old_generation,
            previous_drain,
        })
    }

    fn commit_mount(
        &self,
        descriptor: &PluginDescriptor,
        activation: Activation,
    ) -> Result<PluginHandle, CommitFailure> {
        let plugin_id = descriptor.id();
        let effects = activation.effects.clone();
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);

        let record = match plugins.get_mut(&plugin_id) {
            Some(record)
                if record.state == PluginState::Loading
                    && record.generation == activation.generation =>
            {
                record
            }
            Some(_) => {
                return Err((
                    KernelError::invalid_state_transition(
                        plugin_id,
                        PluginState::Loading,
                        PluginState::Active,
                    ),
                    effects,
                ));
            }
            None => {
                return Err((
                    KernelError::invalid_state_transition(
                        plugin_id,
                        PluginState::Disposed,
                        PluginState::Active,
                    ),
                    effects,
                ));
            }
        };

        if let Err(error) = self.ensure_dependencies(descriptor, None) {
            let _failed = record.state.transition_to(PluginState::Failed, plugin_id);
            return Err((error, effects));
        }

        if let Err(error) = self.inner.scope.publish_staged(&activation.staged, &[]) {
            let _failed = record.state.transition_to(PluginState::Failed, plugin_id);
            return Err((error, effects));
        }

        if let Err(error) = record.state.transition_to(PluginState::Active, plugin_id) {
            return Err((error, effects));
        }
        record.owner = Some(activation.owner);
        record.effects = Some(activation.effects);
        record.plugin = Some(activation.plugin);
        let handle = record.handle();
        drop(plugins);
        drop(_commit);
        Ok(handle)
    }

    fn commit_reload(
        &self,
        plugin_id: PluginId,
        old_generation: Generation,
        old_owner: OwnerId,
        descriptor: &PluginDescriptor,
        activation: Activation,
    ) -> Result<ReloadCommit, CommitFailure> {
        let effects = activation.effects.clone();
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);

        let record = match plugins.get_mut(&plugin_id) {
            Some(record)
                if record.state == PluginState::Active
                    && record.generation == old_generation
                    && record.owner == Some(old_owner) =>
            {
                record
            }
            Some(record) => {
                return Err((
                    KernelError::invalid_state_transition(
                        plugin_id,
                        record.state,
                        PluginState::Active,
                    ),
                    effects,
                ));
            }
            None => {
                return Err((
                    KernelError::invalid_state_transition(
                        plugin_id,
                        PluginState::Disposed,
                        PluginState::Active,
                    ),
                    effects,
                ));
            }
        };

        if let Err(error) = self.ensure_dependencies(descriptor, Some(old_owner)) {
            return Err((error, effects));
        }

        let old_effects = match record.effects.take() {
            Some(effects) => effects,
            None => {
                return Err((
                    KernelError::internal_state("an active plugin record had no effect group"),
                    effects,
                ));
            }
        };

        if let Err(error) = self
            .inner
            .scope
            .publish_staged(&activation.staged, &[old_owner])
        {
            record.effects = Some(old_effects);
            return Err((error, effects));
        }

        record.descriptor = descriptor.clone();
        record.generation = activation.generation;
        record.owner = Some(activation.owner);
        record.state = PluginState::Active;
        record.effects = Some(activation.effects);
        let old_plugin = record.plugin.replace(activation.plugin);
        let handle = record.handle();
        drop(plugins);
        drop(_commit);
        Ok((handle, old_effects, old_plugin))
    }

    fn ensure_dependencies(
        &self,
        descriptor: &PluginDescriptor,
        excluded_owner: Option<OwnerId>,
    ) -> Result<(), KernelError> {
        for declaration in descriptor.requires() {
            match self.inner.scope.resolve_declaration(
                declaration.name(),
                declaration.type_id(),
                declaration.type_name(),
                excluded_owner,
            ) {
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.code(),
                        crate::KernelErrorCode::ServiceNotFound
                            | crate::KernelErrorCode::ServiceOutsideScope
                    ) =>
                {
                    return Err(KernelError::dependency_unavailable(
                        descriptor.id(),
                        declaration.name(),
                        self.inner.scope.id(),
                    ));
                }
                Err(error) => return Err(error),
            }
        }

        for declaration in descriptor.optional_requires() {
            let _optional = self.inner.scope.resolve_declaration(
                declaration.name(),
                declaration.type_id(),
                declaration.type_name(),
                excluded_owner,
            );
        }

        Ok(())
    }

    fn fail_loading(&self, plugin: PluginId, generation: Generation) {
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);
        if let Some(record) = plugins.get_mut(&plugin) {
            if record.generation == generation && record.state == PluginState::Loading {
                let _failed = record.state.transition_to(PluginState::Failed, plugin);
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
            .finish()
    }
}

/// A value snapshot of one plugin activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PluginHandle {
    plugin: PluginId,
    version: PluginVersion,
    generation: Generation,
    state: PluginState,
}

impl PluginHandle {
    /// Returns the plugin identity.
    pub const fn plugin(&self) -> PluginId {
        self.plugin
    }

    /// Returns the plugin version from the current descriptor.
    pub const fn version(&self) -> PluginVersion {
        self.version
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
/// failed before creating effects has nothing to drain and returns `None`.
pub struct UnloadOutcome {
    plugin: PluginId,
    generation: Generation,
    report: Option<DrainReport>,
}

impl UnloadOutcome {
    /// Returns the unloaded plugin identity.
    pub const fn plugin(&self) -> PluginId {
        self.plugin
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
    pub const fn handle(&self) -> PluginHandle {
        self.handle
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

type CommitFailure = (KernelError, EffectGroup);
type ReloadCommit = (PluginHandle, EffectGroup, Option<Box<dyn Plugin>>);

struct KernelInner {
    scope: Scope,
    commit: Mutex<()>,
    plugins: Mutex<BTreeMap<PluginId, PluginRecord>>,
}

impl Drop for KernelInner {
    fn drop(&mut self) {
        let mut plugins = lock(&self.plugins);
        for record in plugins.values_mut() {
            if let Some(effects) = record.effects.take() {
                effects.revoke();
            }
        }
        plugins.clear();
        self.scope.close();
    }
}

struct PluginRecord {
    descriptor: PluginDescriptor,
    state: PluginState,
    generation: Generation,
    owner: Option<OwnerId>,
    plugin: Option<Box<dyn Plugin>>,
    effects: Option<EffectGroup>,
}

impl PluginRecord {
    fn handle(&self) -> PluginHandle {
        PluginHandle {
            plugin: self.descriptor.id(),
            version: self.descriptor.version(),
            generation: self.generation,
            state: self.state,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
