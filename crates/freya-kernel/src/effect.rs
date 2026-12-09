//! Reversible plugin registrations.
//!
//! A plugin does not unregister its services and resources field by field.
//! Every registration is owned by an [`EffectGroup`], which gives the kernel
//! one reversible unit per activation:
//!
//! ```text
//! Active -> Revoking -> Draining -> Disposed
//! ```
//!
//! [`EffectGroup::revoke`] is synchronous and idempotent. It immediately
//! begins removal of every registration from the visible set and rejects new
//! effects. [`EffectGroup::drain`] is asynchronous. It waits for registrations
//! that still have active leases, executes each cleanup in reverse
//! registration order and collects every failure in a [`DrainReport`]. One
//! failed cleanup does not skip the remaining cleanups.
//!
//! Drop is a safety net, not a substitute for drain. When the last handle to a
//! group is dropped without an explicit drain, the group still performs
//! synchronous revoke so registrations cannot remain silently visible.
//! Asynchronous cleanup cannot run from `Drop`; the caller that owns the group
//! is responsible for driving [`EffectGroup::drain`] to completion. Drain
//! deadlines and forced cancellation are deliberately outside this slice; the
//! supervisor above the kernel owns a timeout policy.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use crate::error::KernelError;
use crate::id::{Generation, OwnerId, PluginId};
use crate::lifecycle::PluginState;

/// The future returned by one effect's asynchronous cleanup.
pub type EffectCleanupFuture =
    Pin<Box<dyn Future<Output = Result<(), KernelError>> + Send + 'static>>;

type RevokeFn = Box<dyn FnOnce() + Send + 'static>;
type CleanupFn = Box<dyn FnOnce() -> EffectCleanupFuture + Send + 'static>;

/// One reversible registration.
///
/// An effect separates the two phases that Rust `Drop` cannot combine:
///
/// - `revoke` runs synchronously and removes the registration from the
///   visible set;
/// - `cleanup` runs during asynchronous drain and returns a future that may
///   wait for leases or other in-flight work before releasing final resources.
///
/// Both callbacks are consumed at most once. Creating an effect does not run
/// either callback.
pub struct Effect {
    description: &'static str,
    revoke: Option<RevokeFn>,
    cleanup: Option<CleanupFn>,
}

impl Effect {
    /// Creates an effect from its synchronous revoke callback and its
    /// asynchronous cleanup factory.
    ///
    /// The cleanup factory is invoked only when drain reaches this effect. It
    /// may capture resources that must stay alive while drain waits for
    /// active leases. Callbacks must be `Send` because a host may poll the
    /// drain future on another thread.
    pub fn new<R, C>(description: &'static str, revoke: R, cleanup: C) -> Self
    where
        R: FnOnce() + Send + 'static,
        C: FnOnce() -> EffectCleanupFuture + Send + 'static,
    {
        Self {
            description,
            revoke: Some(Box::new(revoke)),
            cleanup: Some(Box::new(cleanup)),
        }
    }

    /// Returns the human-readable description used in diagnostics.
    pub const fn description(&self) -> &'static str {
        self.description
    }

    fn run_revoke(&mut self) {
        if let Some(revoke) = self.revoke.take() {
            revoke();
        }
    }

    fn into_cleanup(mut self) -> Option<EffectCleanupFuture> {
        self.cleanup.take().map(|cleanup| cleanup())
    }
}

impl std::fmt::Debug for Effect {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Effect")
            .field("description", &self.description)
            .field("revoked", &self.revoke.is_none())
            .finish_non_exhaustive()
    }
}

/// The lifecycle state of an [`EffectGroup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffectGroupState {
    /// Registrations are visible and new effects may be added.
    Active,
    /// Synchronous revoke is in progress or complete; no new effects may be
    /// added.
    Revoking,
    /// Revoke is complete and asynchronous cleanup is in progress.
    Draining,
    /// Every cleanup has run.
    Disposed,
}

impl EffectGroupState {
    /// Returns the stable uppercase spelling for diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "ACTIVE",
            Self::Revoking => "REVOKING",
            Self::Draining => "DRAINING",
            Self::Disposed => "DISPOSED",
        }
    }
}

impl std::fmt::Display for EffectGroupState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The result of draining one effect group.
///
/// `failures` contains every cleanup error in execution order. Drain does not
/// stop at the first failure, so the report is the complete rollback record
/// for the group. A skipped concurrent drain is represented by a
/// [`KernelErrorCode::DrainSkipped`](crate::KernelErrorCode::DrainSkipped)
/// entry rather than silently returning success.
pub struct DrainReport {
    plugin: PluginId,
    owner: OwnerId,
    generation: Generation,
    failures: Vec<KernelError>,
}

impl DrainReport {
    pub(crate) const fn new(plugin: PluginId, owner: OwnerId, generation: Generation) -> Self {
        Self {
            plugin,
            owner,
            generation,
            failures: Vec::new(),
        }
    }

    pub(crate) fn skipped(plugin: PluginId, owner: OwnerId, generation: Generation) -> Self {
        let mut report = Self::new(plugin, owner, generation);
        report
            .failures
            .push(KernelError::drain_skipped(plugin, owner, generation));
        report
    }

    /// Returns the plugin that owned the drained effect group.
    pub const fn plugin(&self) -> PluginId {
        self.plugin
    }

    /// Returns the activation that owned the drained effect group.
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// Returns the generation that owned the drained effect group.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns every cleanup failure in drain order.
    pub fn failures(&self) -> &[KernelError] {
        &self.failures
    }

    /// Returns whether every cleanup succeeded and this caller drove the
    /// drain.
    pub fn is_clean(&self) -> bool {
        self.failures.is_empty()
    }

    /// Consumes the report and converts any cleanup failures into one
    /// [`KernelErrorCode::EffectDrainFailed`](crate::KernelErrorCode::EffectDrainFailed)
    /// error that keeps the complete failure list.
    pub fn into_result(self) -> Result<(), KernelError> {
        if self.failures.is_empty() {
            Ok(())
        } else {
            Err(KernelError::effect_drain_failed(
                self.plugin,
                self.owner,
                self.generation,
                self.failures,
            ))
        }
    }

    pub(crate) fn push_failure(&mut self, failure: KernelError) {
        self.failures.push(failure);
    }
}

impl std::fmt::Debug for DrainReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DrainReport")
            .field("plugin", &self.plugin)
            .field("owner", &self.owner)
            .field("generation", &self.generation)
            .field("failures", &self.failures)
            .finish()
    }
}

/// The owner of every reversible registration made by one plugin activation.
///
/// The group is shared through an [`Arc`]. Clone it when a kernel and a plugin
/// context both need to reach the same registration set; dropping one clone
/// does not revoke while another clone is alive. `Drop` of the last clone
/// performs synchronous revoke.
pub struct EffectGroup {
    inner: Arc<EffectGroupInner>,
}

impl EffectGroup {
    /// Creates an empty active group.
    ///
    /// The kernel creates one group for every mount and reload. Hosts and
    /// tests may create one directly with [`OwnerId::allocate`](crate::OwnerId::allocate)
    /// and [`Generation::allocate`](crate::Generation::allocate).
    pub fn new(plugin: PluginId, owner: OwnerId, generation: Generation) -> Self {
        Self {
            inner: Arc::new(EffectGroupInner {
                plugin,
                owner,
                generation,
                state: Mutex::new(EffectGroupState::Active),
                effects: Mutex::new(Vec::new()),
                revoke_lock: Mutex::new(()),
                revoke_done: AtomicBool::new(false),
                drain_waiter: Mutex::new(None),
            }),
        }
    }

    /// Returns the plugin that owns this group.
    pub fn plugin(&self) -> PluginId {
        self.inner.plugin
    }

    /// Returns the activation that owns this group.
    pub fn owner(&self) -> OwnerId {
        self.inner.owner
    }

    /// Returns the generation that owns this group.
    pub fn generation(&self) -> Generation {
        self.inner.generation
    }

    /// Returns the current state.
    pub fn state(&self) -> EffectGroupState {
        *lock(&self.inner.state)
    }

    /// Adds one effect to the active group.
    ///
    /// Effects are drained in reverse insertion order. Adding fails with
    /// [`KernelErrorCode::InvalidStateTransition`](crate::KernelErrorCode::InvalidStateTransition)
    /// once revoke has begun; callers must not create a registration that the
    /// group can no longer own.
    pub fn add(&self, effect: Effect) -> Result<(), KernelError> {
        let state = lock(&self.inner.state);
        if *state != EffectGroupState::Active {
            return Err(KernelError::invalid_state_transition(
                self.inner.plugin,
                plugin_state_for(*state),
                PluginState::Active,
            ));
        }

        lock(&self.inner.effects).push(effect);
        drop(state);
        Ok(())
    }

    /// Synchronously revokes every registration in the group.
    ///
    /// Revoke is idempotent. It immediately moves the group out of `Active`,
    /// removes every registration from the visible registry and wakes a drain
    /// that is waiting for revoke completion. It never waits for active leases;
    /// that is the asynchronous drain's job.
    pub fn revoke(&self) {
        self.inner.revoke();
    }

    /// Drains the group and returns the complete cleanup report.
    ///
    /// Calling drain on an active group performs revoke first. Drain waits
    /// until every service lease held on the group's registrations has been
    /// released, then executes cleanups in reverse registration order. A
    /// cleanup failure is collected and the next cleanup still runs.
    ///
    /// The future must be driven to completion. Dropping it mid-drain stops
    /// the remaining callbacks; the kernel's upper supervisor is responsible
    /// for drain deadlines and for deciding whether to force revocation. A
    /// second concurrent drain does not execute callbacks again; it returns a
    /// report containing
    /// [`KernelErrorCode::DrainSkipped`](crate::KernelErrorCode::DrainSkipped).
    pub async fn drain(&self) -> DrainReport {
        if self.state() == EffectGroupState::Active {
            self.revoke();
        }
        self.wait_for_revoke().await;

        let effects = {
            let mut state = lock(&self.inner.state);
            match *state {
                EffectGroupState::Revoking => {
                    *state = EffectGroupState::Draining;
                    let mut effects = lock(&self.inner.effects);
                    std::mem::take(&mut *effects)
                }
                EffectGroupState::Draining => {
                    return DrainReport::skipped(
                        self.inner.plugin,
                        self.inner.owner,
                        self.inner.generation,
                    );
                }
                EffectGroupState::Disposed => {
                    return DrainReport::new(
                        self.inner.plugin,
                        self.inner.owner,
                        self.inner.generation,
                    );
                }
                EffectGroupState::Active => {
                    return DrainReport::skipped(
                        self.inner.plugin,
                        self.inner.owner,
                        self.inner.generation,
                    );
                }
            }
        };

        let mut report =
            DrainReport::new(self.inner.plugin, self.inner.owner, self.inner.generation);
        for effect in effects.into_iter().rev() {
            if let Some(cleanup) = effect.into_cleanup() {
                if let Err(failure) = cleanup.await {
                    report.push_failure(failure);
                }
            }
        }

        *lock(&self.inner.state) = EffectGroupState::Disposed;
        report
    }

    async fn wait_for_revoke(&self) {
        if self.inner.revoke_done.load(Ordering::Acquire) {
            return;
        }
        RevokeWait {
            inner: Arc::clone(&self.inner),
        }
        .await;
    }
}

impl Clone for EffectGroup {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl std::fmt::Debug for EffectGroup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EffectGroup")
            .field("plugin", &self.inner.plugin)
            .field("owner", &self.inner.owner)
            .field("generation", &self.inner.generation)
            .field("state", &self.state())
            .finish()
    }
}

struct EffectGroupInner {
    plugin: PluginId,
    owner: OwnerId,
    generation: Generation,
    state: Mutex<EffectGroupState>,
    effects: Mutex<Vec<Effect>>,
    revoke_lock: Mutex<()>,
    revoke_done: AtomicBool,
    drain_waiter: Mutex<Option<Waker>>,
}

impl EffectGroupInner {
    fn revoke(&self) {
        let _revoke = lock(&self.revoke_lock);

        let effects = {
            let mut state = lock(&self.state);
            if *state != EffectGroupState::Active {
                return;
            }
            *state = EffectGroupState::Revoking;
            let mut effects = lock(&self.effects);
            std::mem::take(&mut *effects)
        };

        let mut effects = effects;
        for effect in &mut effects {
            effect.run_revoke();
        }

        lock(&self.effects).extend(effects);
        self.revoke_done.store(true, Ordering::Release);
        wake_one(&self.drain_waiter);
    }
}

impl Drop for EffectGroupInner {
    fn drop(&mut self) {
        self.revoke();
    }
}

struct RevokeWait {
    inner: Arc<EffectGroupInner>,
}

impl Future for RevokeWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut waiter = lock(&self.inner.drain_waiter);
        if self.inner.revoke_done.load(Ordering::Acquire) {
            *waiter = None;
            Poll::Ready(())
        } else {
            *waiter = Some(context.waker().clone());
            Poll::Pending
        }
    }
}

pub(crate) const fn plugin_state_for(state: EffectGroupState) -> PluginState {
    match state {
        EffectGroupState::Active => PluginState::Active,
        EffectGroupState::Revoking | EffectGroupState::Draining => PluginState::Unloading,
        EffectGroupState::Disposed => PluginState::Disposed,
    }
}

fn wake_one(waiter: &Mutex<Option<Waker>>) {
    let waker = lock(waiter).take();
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
