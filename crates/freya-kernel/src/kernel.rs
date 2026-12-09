//! The minimal kernel supervisor.
//!
//! The supervisor owns the shared provider scope and one record per plugin. It
//! serializes state-changing commits with a short mutex, but never holds that
//! mutex across [`Plugin::load`](crate::Plugin::load), the stop hook or effect
//! drain. Load futures run outside the commit lock and publish their staged
//! registrations through one atomic commit.
//!
//! # Scope layout
//!
//! Every activation owns a private child scope of the kernel's shared
//! provider scope. Services registered through
//! [`PluginContext::register_private`](crate::PluginContext::register_private)
//! stay in that child scope, so two plugins may use the same private name
//! without conflict and sibling isolation keeps them apart. Services declared
//! in [`PluginDescriptor::provides`](crate::PluginDescriptor::provides) and
//! registered through [`PluginContext::register`](crate::PluginContext::register)
//! are published to the shared provider scope. A plugin still gets its own
//! activation owner, generation, staged registries and effect group, which are
//! the transactional and revocation units.
//!
//! Publication is owner-precise: unload removes only that activation's
//! provider registrations and closes only its private scope. Reload retires
//! the old owner's registrations while the new generation is published, and a
//! failure before publication leaves the old generation untouched.
//!
//! # Dependencies
//!
//! A mount checks every required injection against the shared provider scope
//! before loading and again before publication. A missing required service
//! fails the mount with
//! [`KernelErrorCode::DependencyUnavailable`](crate::KernelErrorCode::DependencyUnavailable).
//! Optional injections may be absent. This slice does not schedule PENDING
//! plugins, wait for services to appear or wake dependents after a provider
//! change; those behaviours belong to the dependency stage that follows.
//!
//! # Reload and cancellation
//!
//! A reload loads a new plugin instance and generation while the old
//! generation remains active. Publication atomically retires the old
//! activation's registrations and inserts the new staged set. Existing handles
//! and leases keep the old values; the reload then revokes and drains the old
//! effect group, so the old generation is released only after its leases are
//! gone. If the new load or publication fails, the old generation stays
//! active.
//!
//! [`Kernel::reload_with_cancellation`] and
//! [`Kernel::unload_with_cancellation`] accept an optional
//! [`Cancellation`](crate::Cancellation). Cancelling while the old effect
//! group still waits for leases returns
//! [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
//! with the still-active lease count, keeps the new generation active (or the
//! unload record `UNLOADING`), and records the revoked group in the kernel's
//! pending drains. [`Kernel::drain_pending`] finishes them once the leases are
//! released.
//!
//! # Shutdown
//!
//! [`Kernel::shutdown`] is the coordinated path: revoke, stop, drain, close
//! the provider scope and report every plugin's drain result. It is
//! idempotent. `Drop` is only a synchronous safety net; it revokes remaining
//! groups and records a
//! [`KernelErrorCode::DrainSkipped`](crate::KernelErrorCode::DrainSkipped)
//! diagnostic per group, exposed through [`Kernel::diagnostics`].
//!
//! # Drain deadlines
//!
//! This kernel has no executor and no timer. It awaits effect drain but does
//! not impose a timeout. A supervisor that needs a deadline cancels the
//! [`Cancellation`](crate::Cancellation) it passed in; the kernel reports the
//! result rather than inventing a clock.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::cancel::Cancellation;
use crate::effect::{DrainOutcome, DrainReport, EffectGroup};
use crate::error::KernelError;
use crate::id::{Generation, OwnerId, PluginId};
use crate::lifecycle::{self, Activation, PluginState};
use crate::plugin::{Plugin, PluginDescriptor, PluginVersion};
use crate::scope::Scope;
use crate::service::{LeasedService, ServiceHandle, ServiceKey};

/// The kernel supervisor.
///
/// Cloning a kernel shares the same provider scope, plugin records, pending
/// drains and diagnostics. All state-changing operations commit serially
/// through the same supervisor state; a clone is a handle, not a second
/// kernel.
///
/// # Drop
///
/// Dropping the last kernel handle revokes every remaining effect group
/// synchronously, closes every plugin scope and the provider scope so no
/// service stays silently visible, and records a `DRAIN_SKIPPED` diagnostic
/// per revoked group. `Drop` cannot await, so stop hooks and asynchronous
/// drain are not run on this path. Hosts that need those phases call
/// [`Kernel::shutdown`] before dropping the kernel.
pub struct Kernel {
    inner: Arc<KernelInner>,
}

impl Kernel {
    /// Creates a kernel with an empty root provider scope.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(KernelInner {
                scope: Scope::new_root(),
                commit: Mutex::new(()),
                plugins: Mutex::new(BTreeMap::new()),
                pending_drains: Mutex::new(Vec::new()),
                diagnostics: Arc::new(KernelDiagnosticsInner::new()),
                shutdown_complete: AtomicBool::new(false),
            }),
        }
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
    /// A group enters this list when a cancellable reload or unload is
    /// cancelled during drain. [`Kernel::drain_pending`] removes entries once
    /// their cleanups complete.
    pub fn pending_drain_count(&self) -> usize {
        lock(&self.inner.pending_drains).len()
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
    /// lock against a fresh private child scope; its registrations remain
    /// staged until the whole set can be published atomically.
    ///
    /// Publication validates the state transition before mutating either
    /// scope, publishes the private set first and the declared provides
    /// second, and retracts anything it already published if a later step
    /// fails. The record becomes `ACTIVE` in the same commit, so a failed
    /// publication leaves the record `FAILED` and no service behind.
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
                    scope: None,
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
                let error = wrap_publication_error(plugin_id, generation, error);
                Err(lifecycle::rollback(&effects, error).await)
            }
        }
    }

    /// Unloads one plugin asynchronously.
    ///
    /// Unload revokes the plugin's registrations synchronously, closes its
    /// private scope, calls the optional stop hook, drains every effect and
    /// then removes the record.
    /// A cleanup failure is reported in the returned [`UnloadOutcome`]; it
    /// does not prevent the record from being removed.
    ///
    /// Unloading an absent or already disposed plugin is idempotent and
    /// returns `Ok(None)`. Unloading a plugin while it is still `PENDING` or
    /// `LOADING` is an invalid transition and returns
    /// [`KernelErrorCode::InvalidStateTransition`](crate::KernelErrorCode::InvalidStateTransition).
    pub async fn unload(&self, plugin: PluginId) -> Result<Option<UnloadOutcome>, KernelError> {
        self.unload_with_cancellation(plugin, None).await
    }

    /// Unloads one plugin with an optional cancellation signal.
    ///
    /// This has the same effects as [`Kernel::unload`]. If `cancellation` is
    /// signalled while the revoked effect group still waits for active
    /// leases, the call stops waiting and returns
    /// [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
    /// with the active lease count. The plugin is already revoked and its
    /// private scope is closed; the record stays `UNLOADING` until
    /// [`Kernel::drain_pending`] completes the remaining cleanup and removes
    /// it.
    pub async fn unload_with_cancellation(
        &self,
        plugin: PluginId,
        cancellation: Option<&Cancellation>,
    ) -> Result<Option<UnloadOutcome>, KernelError> {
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
                record.owner,
                record.effects.take(),
                record.scope.take(),
                record.plugin.take(),
            )
        };

        let (generation, owner, effects, activation_scope, plugin_instance) = taken;
        if let Some(effects) = &effects {
            effects.revoke();
        }
        if let Some(scope) = activation_scope {
            scope.close();
        }

        let mut plugin_instance = plugin_instance;
        let mut stop_failures = Vec::new();
        if let Some(instance) = plugin_instance.as_mut() {
            if let Err(error) = instance.stop().await {
                stop_failures.push(error);
            }
        }

        let effects = match effects {
            Some(effects) => effects,
            None => {
                self.finish_unload(plugin);
                return Ok(Some(UnloadOutcome {
                    plugin,
                    generation,
                    report: None,
                }));
            }
        };

        match drain_effects(&effects, cancellation).await {
            DrainOutcome::Completed(mut report) => {
                for failure in stop_failures {
                    report.push_failure(failure);
                }
                self.finish_unload(plugin);
                Ok(Some(UnloadOutcome {
                    plugin,
                    generation,
                    report: Some(report),
                }))
            }
            DrainOutcome::Cancelled { active_leases } => {
                let owner = match owner {
                    Some(owner) => owner,
                    None => {
                        self.record_pending_drain(PendingDrain {
                            plugin,
                            generation,
                            effects,
                            failures: stop_failures,
                        });
                        return Err(KernelError::internal_state(
                            "an unloaded activation with effects had no owner",
                        ));
                    }
                };
                self.record_pending_drain(PendingDrain {
                    plugin,
                    generation,
                    effects,
                    failures: stop_failures,
                });
                Err(KernelError::drain_cancelled(
                    plugin,
                    owner,
                    generation,
                    active_leases,
                ))
            }
        }
    }

    /// Reloads one plugin asynchronously from a fresh instance.
    ///
    /// The new generation is loaded while the old generation remains active.
    /// Publication atomically retires the old activation's registrations and
    /// inserts the new staged set, so there is no window in which both
    /// generations are visible. The call then revokes, closes the old private
    /// scope and drains the old effect group; it does not complete until every
    /// old lease has been released. New resolutions observe the new generation
    /// as soon as publication commits, before the old drain completes.
    ///
    /// Existing handles and leases remain valid; they keep the old value and
    /// old generation. A load or publication failure leaves the old
    /// generation active and returns
    /// [`KernelErrorCode::PluginLoadFailed`](crate::KernelErrorCode::PluginLoadFailed).
    /// Reloading a plugin that is not active returns
    /// [`KernelErrorCode::InvalidStateTransition`](crate::KernelErrorCode::InvalidStateTransition).
    pub async fn reload(&self, plugin: Box<dyn Plugin>) -> Result<ReloadOutcome, KernelError> {
        self.reload_with_cancellation(plugin, None).await
    }

    /// Reloads one plugin with an optional cancellation signal.
    ///
    /// This has the same effects as [`Kernel::reload`]. If `cancellation` is
    /// signalled while the replaced generation still waits for active leases,
    /// the call stops waiting and returns
    /// [`KernelErrorCode::DrainCancelled`](crate::KernelErrorCode::DrainCancelled)
    /// with the active lease count. The new generation stays active; the old
    /// revoked group is recorded in the kernel's pending drains and finished
    /// by [`Kernel::drain_pending`].
    pub async fn reload_with_cancellation(
        &self,
        plugin: Box<dyn Plugin>,
        cancellation: Option<&Cancellation>,
    ) -> Result<ReloadOutcome, KernelError> {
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
        let (handle, old_effects, old_scope, old_plugin) = match committed {
            Ok(committed) => committed,
            Err((error, effects)) => {
                let error = wrap_publication_error(plugin_id, generation, error);
                return Err(lifecycle::rollback(&effects, error).await);
            }
        };

        old_effects.revoke();
        if let Some(scope) = old_scope {
            scope.close();
        }

        let mut old_plugin = old_plugin;
        let mut stop_failures = Vec::new();
        if let Some(instance) = old_plugin.as_mut() {
            if let Err(error) = instance.stop().await {
                stop_failures.push(error);
            }
        }

        match drain_effects(&old_effects, cancellation).await {
            DrainOutcome::Completed(mut previous_drain) => {
                for failure in stop_failures {
                    previous_drain.push_failure(failure);
                }
                Ok(ReloadOutcome {
                    handle,
                    previous_generation: old_generation,
                    previous_drain,
                })
            }
            DrainOutcome::Cancelled { active_leases } => {
                self.record_pending_drain(PendingDrain {
                    plugin: plugin_id,
                    generation: old_generation,
                    effects: old_effects,
                    failures: stop_failures,
                });
                Err(KernelError::drain_cancelled(
                    plugin_id,
                    old_owner,
                    old_generation,
                    active_leases,
                ))
            }
        }
    }

    /// Finishes every effect group that a cancelled reload or unload left
    /// revoked.
    ///
    /// Each pending group is drained with no cancellation token, so the future
    /// completes once every outstanding lease is released and every cleanup
    /// has run. Reports are returned in entry order. A record that was left
    /// `UNLOADING` by a cancelled unload transitions to `DISPOSED` and is
    /// removed when its group finishes; a reload leaves the active record
    /// untouched because it belongs to a different generation.
    ///
    /// A second call returns an empty vector when nothing is pending. The
    /// kernel does not add a timeout: a lease that is never released keeps the
    /// method waiting, and the host decides how to handle that condition.
    pub async fn drain_pending(&self) -> Vec<DrainReport> {
        let pending = {
            let mut pending = lock(&self.inner.pending_drains);
            std::mem::take(&mut *pending)
        };

        let mut reports = Vec::with_capacity(pending.len());
        for entry in pending {
            let mut report = entry.effects.drain().await;
            for failure in entry.failures {
                report.push_failure(failure);
            }
            self.finish_pending_unload(entry.plugin, entry.generation);
            reports.push(report);
        }
        reports
    }

    /// Shuts the kernel down and returns one report per activation.
    ///
    /// The sequence is: revoke every remaining effect group, close every
    /// plugin's private scope, run every stop hook, drain every group and
    /// every pending drain, close the provider scope and mark the kernel
    /// complete. The call is idempotent; a second call returns an empty
    /// vector and does not error.
    ///
    /// A plugin that failed before it created effects has no drain report and
    /// reports `None`. A shutdown does not impose a drain deadline; a host
    /// that needs one should unload with a [`Cancellation`] first and then
    /// call [`Kernel::drain_pending`] or this method.
    pub async fn shutdown(&self) -> Vec<PluginShutdownReport> {
        if self.inner.shutdown_complete.load(Ordering::Acquire) {
            return Vec::new();
        }

        let (records, pending_drains) = {
            let _commit = lock(&self.inner.commit);
            let mut plugins = lock(&self.inner.plugins);
            let mut pending = lock(&self.inner.pending_drains);
            (std::mem::take(&mut *plugins), std::mem::take(&mut *pending))
        };

        let pending_keys = pending_drains
            .iter()
            .map(|entry| (entry.plugin, entry.generation))
            .collect::<BTreeSet<_>>();

        let mut activations = Vec::with_capacity(records.len());
        for (plugin, mut record) in records {
            let effects = record.effects.take();
            if let Some(effects) = &effects {
                effects.revoke();
            }
            if let Some(scope) = record.scope.take() {
                scope.close();
            }
            activations.push(ShutdownActivation {
                plugin,
                owner: record.owner,
                generation: record.generation,
                effects,
                plugin_instance: record.plugin,
                stop_failures: Vec::new(),
            });
        }

        for activation in &mut activations {
            if let Some(instance) = activation.plugin_instance.as_mut() {
                if let Err(error) = instance.stop().await {
                    activation.stop_failures.push(error);
                }
            }
        }

        let mut reports = Vec::with_capacity(activations.len() + pending_drains.len());
        for activation in activations {
            let covered_by_pending = activation.effects.is_none()
                && pending_keys.contains(&(activation.plugin, activation.generation));
            if covered_by_pending {
                continue;
            }

            let report = match activation.effects {
                Some(effects) => {
                    let mut report = effects.drain().await;
                    for failure in activation.stop_failures {
                        report.push_failure(failure);
                    }
                    Some(report)
                }
                None => stop_only_report(
                    activation.plugin,
                    activation.owner,
                    activation.generation,
                    activation.stop_failures,
                ),
            };
            reports.push(PluginShutdownReport {
                plugin: activation.plugin,
                generation: activation.generation,
                report,
            });
        }

        for entry in pending_drains {
            let mut report = entry.effects.drain().await;
            for failure in entry.failures {
                report.push_failure(failure);
            }
            reports.push(PluginShutdownReport {
                plugin: entry.plugin,
                generation: entry.generation,
                report: Some(report),
            });
        }

        self.inner.scope.close();
        self.inner.shutdown_complete.store(true, Ordering::Release);
        reports
    }

    fn commit_mount(
        &self,
        descriptor: &PluginDescriptor,
        activation: Activation,
    ) -> Result<PluginHandle, CommitFailure> {
        let Activation {
            plugin,
            owner,
            generation,
            effects,
            scope,
            provides,
            private,
        } = activation;
        let plugin_id = descriptor.id();
        let effect_handle = effects.clone();
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);

        let record = match plugins.get_mut(&plugin_id) {
            Some(record)
                if record.state == PluginState::Loading && record.generation == generation =>
            {
                record
            }
            Some(_) => {
                scope.close();
                return Err((
                    KernelError::invalid_state_transition(
                        plugin_id,
                        PluginState::Loading,
                        PluginState::Active,
                    ),
                    effect_handle,
                ));
            }
            None => {
                scope.close();
                return Err((
                    KernelError::invalid_state_transition(
                        plugin_id,
                        PluginState::Disposed,
                        PluginState::Active,
                    ),
                    effect_handle,
                ));
            }
        };

        if !record.state.can_transition_to(PluginState::Active) {
            scope.close();
            return Err((
                KernelError::invalid_state_transition(plugin_id, record.state, PluginState::Active),
                effect_handle,
            ));
        }

        if let Err(error) = self.ensure_dependencies(descriptor, None) {
            let _failed = record.state.transition_to(PluginState::Failed, plugin_id);
            scope.close();
            return Err((error, effect_handle));
        }

        if let Err(error) = scope.publish_staged(&private, &[]) {
            let _failed = record.state.transition_to(PluginState::Failed, plugin_id);
            scope.close();
            return Err((error, effect_handle));
        }

        if let Err(error) = self.inner.scope.publish_staged(&provides, &[]) {
            scope.close();
            let _failed = record.state.transition_to(PluginState::Failed, plugin_id);
            return Err((error, effect_handle));
        }

        if let Err(error) = record.state.transition_to(PluginState::Active, plugin_id) {
            self.inner.scope.retract_published(&provides);
            scope.close();
            let _failed = record.state.transition_to(PluginState::Failed, plugin_id);
            return Err((error, effect_handle));
        }

        record.owner = Some(owner);
        record.scope = Some(scope);
        record.effects = Some(effects);
        record.plugin = Some(plugin);
        Ok(record.handle())
    }

    fn commit_reload(
        &self,
        plugin_id: PluginId,
        old_generation: Generation,
        old_owner: OwnerId,
        descriptor: &PluginDescriptor,
        activation: Activation,
    ) -> Result<ReloadCommit, CommitFailure> {
        let Activation {
            plugin,
            owner,
            generation,
            effects,
            scope,
            provides,
            private,
        } = activation;
        let effect_handle = effects.clone();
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
                scope.close();
                return Err((
                    KernelError::invalid_state_transition(
                        plugin_id,
                        record.state,
                        PluginState::Active,
                    ),
                    effect_handle,
                ));
            }
            None => {
                scope.close();
                return Err((
                    KernelError::invalid_state_transition(
                        plugin_id,
                        PluginState::Disposed,
                        PluginState::Active,
                    ),
                    effect_handle,
                ));
            }
        };

        if let Err(error) = self.ensure_dependencies(descriptor, Some(old_owner)) {
            scope.close();
            return Err((error, effect_handle));
        }

        let old_effects = match record.effects.take() {
            Some(effects) => effects,
            None => {
                scope.close();
                return Err((
                    KernelError::internal_state("an active plugin record had no effect group"),
                    effect_handle,
                ));
            }
        };
        let old_scope = record.scope.take();
        let old_plugin = record.plugin.take();

        if let Err(error) = scope.publish_staged(&private, &[old_owner]) {
            record.effects = Some(old_effects);
            record.scope = old_scope;
            record.plugin = old_plugin;
            scope.close();
            return Err((error, effect_handle));
        }

        if let Err(error) = self.inner.scope.publish_staged(&provides, &[old_owner]) {
            record.effects = Some(old_effects);
            record.scope = old_scope;
            record.plugin = old_plugin;
            scope.close();
            return Err((error, effect_handle));
        }

        record.descriptor = descriptor.clone();
        record.generation = generation;
        record.owner = Some(owner);
        record.scope = Some(scope);
        record.state = PluginState::Active;
        record.effects = Some(effects);
        record.plugin = Some(plugin);
        Ok((record.handle(), old_effects, old_scope, old_plugin))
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

    fn finish_unload(&self, plugin: PluginId) {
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

    fn finish_pending_unload(&self, plugin: PluginId, generation: Generation) {
        let _commit = lock(&self.inner.commit);
        let mut plugins = lock(&self.inner.plugins);
        let removable = plugins
            .get(&plugin)
            .map(|record| record.state == PluginState::Unloading && record.generation == generation)
            .unwrap_or(false);
        if removable {
            if let Some(record) = plugins.get_mut(&plugin) {
                let _disposed = record.state.transition_to(PluginState::Disposed, plugin);
            }
            let _removed = plugins.remove(&plugin);
        }
    }

    fn record_pending_drain(&self, pending: PendingDrain) {
        lock(&self.inner.pending_drains).push(pending);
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

/// The result of shutting down one plugin activation.
///
/// `report` is `Some` when the activation owned an effect group. A plugin that
/// never created effects reports `None`.
pub struct PluginShutdownReport {
    plugin: PluginId,
    generation: Generation,
    report: Option<DrainReport>,
}

impl PluginShutdownReport {
    /// Returns the plugin identity.
    pub const fn plugin(&self) -> PluginId {
        self.plugin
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
            .field("plugin", &self.plugin)
            .field("generation", &self.generation)
            .field("report", &self.report)
            .finish()
    }
}

type CommitFailure = (KernelError, EffectGroup);
type ReloadCommit = (
    PluginHandle,
    EffectGroup,
    Option<Scope>,
    Option<Box<dyn Plugin>>,
);

struct KernelInner {
    scope: Scope,
    commit: Mutex<()>,
    plugins: Mutex<BTreeMap<PluginId, PluginRecord>>,
    pending_drains: Mutex<Vec<PendingDrain>>,
    diagnostics: Arc<KernelDiagnosticsInner>,
    shutdown_complete: AtomicBool,
}

impl Drop for KernelInner {
    fn drop(&mut self) {
        let graceful = self.shutdown_complete.load(Ordering::Acquire);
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
            if let Some(effects) = record.effects.take() {
                if !graceful {
                    lock(&self.diagnostics.skipped_drains).push(KernelError::drain_skipped(
                        record.descriptor.id(),
                        effects.owner(),
                        effects.generation(),
                    ));
                }
                effects.revoke();
            }
            if let Some(scope) = record.scope.take() {
                scope.close();
            }
        }

        if !graceful {
            for entry in &pending_drains {
                lock(&self.diagnostics.skipped_drains).push(KernelError::drain_skipped(
                    entry.plugin,
                    entry.effects.owner(),
                    entry.effects.generation(),
                ));
            }
        }
        for entry in &pending_drains {
            entry.effects.revoke();
        }

        plugins.clear();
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
}

struct PluginRecord {
    descriptor: PluginDescriptor,
    state: PluginState,
    generation: Generation,
    owner: Option<OwnerId>,
    scope: Option<Scope>,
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

struct PendingDrain {
    plugin: PluginId,
    generation: Generation,
    effects: EffectGroup,
    failures: Vec<KernelError>,
}

struct ShutdownActivation {
    plugin: PluginId,
    owner: Option<OwnerId>,
    generation: Generation,
    effects: Option<EffectGroup>,
    plugin_instance: Option<Box<dyn Plugin>>,
    stop_failures: Vec<KernelError>,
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

fn wrap_publication_error(
    plugin: PluginId,
    generation: Generation,
    error: KernelError,
) -> KernelError {
    match error {
        KernelError::PluginLoadFailed { .. } | KernelError::DependencyUnavailable { .. } => error,
        other => KernelError::plugin_load_failed(plugin, generation, other, Vec::new()),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
