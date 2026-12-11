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
//! A drain can also be cancelled through [`EffectGroup::drain_with_cancellation`].
//! Cancellation is checked between cleanups and while a cleanup waits for
//! leases. A cancelled drain leaves the group revoked and resumable: the
//! effects that have not run stay owned by the group, and a later drain
//! continues from that point. This is what lets the kernel record a pending
//! drain and finish it once the last lease is released.
//!
//! Drop is a safety net, not a substitute for drain. When the last handle to a
//! group is dropped without an explicit drain, the group still performs
//! synchronous revoke so registrations cannot remain silently visible.
//! Asynchronous cleanup cannot run from `Drop`; the caller that owns the group
//! is responsible for driving [`EffectGroup::drain`] to completion. Drain
//! deadlines and forced cancellation policy remain outside this crate; the
//! supervisor above the kernel owns the clock and cancels a
//! [`Cancellation`](crate::Cancellation) when its deadline expires.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use crate::cancel::Cancellation;
use crate::error::KernelError;
use crate::id::{Generation, KernelName, OwnerId, PluginId};
use crate::lifecycle::PluginState;
use crate::service::LeaseState;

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
    description: KernelName,
    revoke: Option<RevokeFn>,
    cleanup: Option<CleanupFn>,
    lease: Option<Arc<LeaseState>>,
}

impl Effect {
    /// Creates an effect from its synchronous revoke callback and its
    /// asynchronous cleanup factory.
    ///
    /// The cleanup factory is invoked only when drain reaches this effect. It
    /// may capture resources that must stay alive while drain waits for
    /// active leases. Callbacks must be `Send` because a host may poll the
    /// drain future on another thread.
    pub fn new<R, C>(description: impl Into<KernelName>, revoke: R, cleanup: C) -> Self
    where
        R: FnOnce() + Send + 'static,
        C: FnOnce() -> EffectCleanupFuture + Send + 'static,
    {
        Self {
            description: description.into(),
            revoke: Some(Box::new(revoke)),
            cleanup: Some(Box::new(cleanup)),
            lease: None,
        }
    }

    /// Creates an effect whose cleanup waits for one service lease.
    ///
    /// The kernel uses this for service registrations so a cancelled drain
    /// can report how many leases still protect the group.
    pub(crate) fn with_lease<R, C>(
        description: impl Into<KernelName>,
        lease: Arc<LeaseState>,
        revoke: R,
        cleanup: C,
    ) -> Self
    where
        R: FnOnce() + Send + 'static,
        C: FnOnce() -> EffectCleanupFuture + Send + 'static,
    {
        Self {
            description: description.into(),
            revoke: Some(Box::new(revoke)),
            cleanup: Some(Box::new(cleanup)),
            lease: Some(lease),
        }
    }

    /// Returns the human-readable description used in diagnostics.
    pub fn description(&self) -> &str {
        self.description.as_str()
    }

    fn run_revoke(&mut self) {
        if let Some(revoke) = self.revoke.take() {
            revoke();
        }
    }

    fn split(mut self) -> (Option<EffectCleanupFuture>, Option<Arc<LeaseState>>) {
        let cleanup = self.cleanup.take().map(|cleanup| cleanup());
        (cleanup, self.lease)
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
    pub(crate) fn new(plugin: PluginId, owner: OwnerId, generation: Generation) -> Self {
        Self {
            plugin,
            owner,
            generation,
            failures: Vec::new(),
        }
    }

    pub(crate) fn skipped(plugin: PluginId, owner: OwnerId, generation: Generation) -> Self {
        let mut report = Self::new(plugin.clone(), owner, generation);
        report
            .failures
            .push(KernelError::drain_skipped(plugin, owner, generation));
        report
    }

    /// Returns the plugin that owned the drained effect group.
    pub fn plugin(&self) -> PluginId {
        self.plugin.clone()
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

    pub(crate) fn take_failures(&mut self) -> Vec<KernelError> {
        std::mem::take(&mut self.failures)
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

/// The result of one cancellable drain attempt.
pub enum DrainOutcome {
    /// Every cleanup ran and the group is disposed.
    Completed(DrainReport),
    /// The caller cancelled the attempt before every cleanup ran.
    ///
    /// The group is already revoked, so its registrations are no longer
    /// visible. The remaining effects stay owned by the group and a later
    /// drain resumes them in the same reverse order.
    Cancelled {
        /// The number of leases still protecting the group's registrations
        /// when the attempt stopped.
        active_leases: usize,
    },
}

impl std::fmt::Debug for DrainOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completed(report) => formatter.debug_tuple("Completed").field(report).finish(),
            Self::Cancelled { active_leases } => formatter
                .debug_struct("Cancelled")
                .field("active_leases", active_leases)
                .finish(),
        }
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
                drain_state: Mutex::new(DrainState::default()),
                revoke_lock: Mutex::new(()),
                driver: AtomicBool::new(false),
            }),
        }
    }

    /// Returns the plugin that owns this group.
    pub fn plugin(&self) -> PluginId {
        self.inner.plugin.clone()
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
                self.inner.plugin.clone(),
                plugin_state_for(*state),
                PluginState::Active,
            ));
        }

        lock(&self.inner.drain_state).effects.push(effect);
        drop(state);
        Ok(())
    }

    /// Synchronously revokes every registration in the group.
    ///
    /// Revoke is idempotent. It immediately moves the group out of `Active`,
    /// removes every registration from the visible registry and completes
    /// before returning. It never waits for active leases; that is the
    /// asynchronous drain's job.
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
    /// the current wait but does not lose the remaining effects: a later drain
    /// resumes from the same position. A concurrent drain while another
    /// driver is active does not execute callbacks again; it returns a report
    /// containing
    /// [`KernelErrorCode::DrainSkipped`](crate::KernelErrorCode::DrainSkipped).
    pub async fn drain(&self) -> DrainReport {
        match self.start_drain(None).await {
            DrainOutcome::Completed(report) => report,
            // Without a cancellation token there is nothing that can cancel
            // the attempt, so this branch records an internal invariant
            // failure rather than silently reporting a clean drain.
            DrainOutcome::Cancelled { .. } => {
                let mut report = DrainReport::new(
                    self.inner.plugin.clone(),
                    self.inner.owner,
                    self.inner.generation,
                );
                report.push_failure(KernelError::internal_state(
                    "a drain without a cancellation token reported cancellation",
                ));
                report
            }
        }
    }

    /// Drains the group until completion or until `cancellation` is signalled.
    ///
    /// Cancellation is checked before each cleanup and while a cleanup waits
    /// for leases. A cancelled attempt leaves the group revoked and resumable;
    /// call [`EffectGroup::drain`] again later to finish the remaining
    /// cleanups.
    pub fn drain_with_cancellation(&self, cancellation: &Cancellation) -> DrainFuture {
        self.start_drain(Some(cancellation.clone()))
    }

    fn start_drain(&self, cancellation: Option<Cancellation>) -> DrainFuture {
        self.revoke();

        let driver_acquired = self
            .inner
            .driver
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();

        if !driver_acquired {
            return DrainFuture::immediate(DrainOutcome::Completed(DrainReport::skipped(
                self.inner.plugin.clone(),
                self.inner.owner,
                self.inner.generation,
            )));
        }

        {
            let mut state = lock(&self.inner.state);
            match *state {
                EffectGroupState::Active | EffectGroupState::Revoking => {
                    *state = EffectGroupState::Draining;
                }
                EffectGroupState::Draining => {}
                EffectGroupState::Disposed => {
                    self.inner.driver.store(false, Ordering::Release);
                    return DrainFuture::immediate(DrainOutcome::Completed(DrainReport::new(
                        self.inner.plugin.clone(),
                        self.inner.owner,
                        self.inner.generation,
                    )));
                }
            }
        }

        let mut report = DrainReport::new(
            self.inner.plugin.clone(),
            self.inner.owner,
            self.inner.generation,
        );
        for failure in std::mem::take(&mut lock(&self.inner.drain_state).failures) {
            report.push_failure(failure);
        }

        DrainFuture {
            state: DrainFutureState::Running {
                group: self.clone(),
                cancellation,
                report,
            },
        }
    }

    fn pending_lease_count(&self) -> usize {
        let drain_state = lock(&self.inner.drain_state);
        let pending = drain_state
            .effects
            .iter()
            .filter_map(|effect| effect.lease.as_ref())
            .map(|lease| lease.active_count())
            .sum::<usize>();
        let in_flight = drain_state
            .in_flight
            .as_ref()
            .and_then(|cleanup| cleanup.lease.as_ref())
            .map(|lease| lease.active_count())
            .unwrap_or_default();
        pending + in_flight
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

/// The future returned by [`EffectGroup::drain_with_cancellation`].
///
/// The future keeps its progress in the effect group, not in its own fields,
/// so dropping it parks the attempt instead of discarding pending cleanups.
pub struct DrainFuture {
    state: DrainFutureState,
}

enum DrainFutureState {
    Immediate(Option<DrainOutcome>),
    Running {
        group: EffectGroup,
        cancellation: Option<Cancellation>,
        report: DrainReport,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainStep {
    Progress,
    Waiting,
    Cancelled,
    Finished,
}

impl DrainFuture {
    fn immediate(outcome: DrainOutcome) -> Self {
        Self {
            state: DrainFutureState::Immediate(Some(outcome)),
        }
    }

    fn is_cancelled(&self) -> bool {
        match &self.state {
            DrainFutureState::Immediate(_) => false,
            DrainFutureState::Running { cancellation, .. } => cancellation
                .as_ref()
                .map(Cancellation::is_cancelled)
                .unwrap_or(false),
        }
    }

    fn parts(&mut self) -> (&EffectGroup, &mut Option<Cancellation>, &mut DrainReport) {
        match &mut self.state {
            DrainFutureState::Running {
                group,
                cancellation,
                report,
            } => (group, cancellation, report),
            DrainFutureState::Immediate(_) => {
                panic!("an immediate drain future has no drain to advance")
            }
        }
    }

    fn step(&mut self, context: &mut Context<'_>) -> DrainStep {
        let (group, cancellation, report) = self.parts();

        let in_flight = lock(&group.inner.drain_state).in_flight.take();
        if let Some(mut cleanup) = in_flight {
            return match cleanup.future.as_mut().poll(context) {
                Poll::Ready(Ok(())) => DrainStep::Progress,
                Poll::Ready(Err(failure)) => {
                    report.push_failure(failure);
                    DrainStep::Progress
                }
                Poll::Pending => {
                    lock(&group.inner.drain_state).in_flight = Some(cleanup);
                    if let Some(cancellation) = cancellation {
                        cancellation.register_waker(context.waker());
                        if cancellation.is_cancelled() {
                            return DrainStep::Cancelled;
                        }
                    }
                    DrainStep::Waiting
                }
            };
        }

        let Some(effect) = lock(&group.inner.drain_state).effects.pop() else {
            return DrainStep::Finished;
        };
        let (cleanup, lease) = effect.split();
        if let Some(future) = cleanup {
            lock(&group.inner.drain_state).in_flight = Some(InFlightCleanup { future, lease });
        }
        DrainStep::Progress
    }

    fn complete(&mut self) -> Poll<DrainOutcome> {
        let outcome = self.finish();
        // Keep an already-determined state so a repeated poll is rejected
        // instead of fabricating a second report.
        self.state = DrainFutureState::Immediate(None);
        Poll::Ready(outcome)
    }

    fn finish(&mut self) -> DrainOutcome {
        let (group, cancellation, report) = self.parts();
        group.inner.driver.store(false, Ordering::Release);

        let cancelled = cancellation
            .as_ref()
            .map(Cancellation::is_cancelled)
            .unwrap_or(false);
        if cancelled {
            let failures = report.take_failures();
            let active_leases = group.pending_lease_count();
            lock(&group.inner.drain_state).failures.extend(failures);
            return DrainOutcome::Cancelled { active_leases };
        }

        *lock(&group.inner.state) = EffectGroupState::Disposed;
        DrainOutcome::Completed(std::mem::replace(
            report,
            DrainReport::new(
                group.inner.plugin.clone(),
                group.inner.owner,
                group.inner.generation,
            ),
        ))
    }
}

impl Future for DrainFuture {
    type Output = DrainOutcome;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<DrainOutcome> {
        let this = self.get_mut();

        if let DrainFutureState::Immediate(outcome) = &mut this.state {
            return match outcome.take() {
                Some(outcome) => Poll::Ready(outcome),
                None => panic!("a completed drain future was polled again"),
            };
        }

        loop {
            if this.is_cancelled() {
                return this.complete();
            }

            match this.step(context) {
                DrainStep::Progress => {}
                DrainStep::Waiting => return Poll::Pending,
                DrainStep::Cancelled | DrainStep::Finished => return this.complete(),
            }
        }
    }
}

impl Drop for DrainFuture {
    fn drop(&mut self) {
        if let DrainFutureState::Running { group, report, .. } = &mut self.state {
            let failures = report.take_failures();
            lock(&group.inner.drain_state).failures.extend(failures);
            group.inner.driver.store(false, Ordering::Release);
        }
    }
}

impl std::fmt::Debug for DrainFuture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.state {
            DrainFutureState::Immediate(outcome) => formatter
                .debug_struct("DrainFuture")
                .field("immediate", outcome)
                .finish(),
            DrainFutureState::Running { group, .. } => formatter
                .debug_struct("DrainFuture")
                .field("group", group)
                .finish_non_exhaustive(),
        }
    }
}

struct EffectGroupInner {
    plugin: PluginId,
    owner: OwnerId,
    generation: Generation,
    state: Mutex<EffectGroupState>,
    drain_state: Mutex<DrainState>,
    revoke_lock: Mutex<()>,
    driver: AtomicBool,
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
            let mut drain_state = lock(&self.drain_state);
            std::mem::take(&mut drain_state.effects)
        };

        let mut effects = effects;
        for effect in &mut effects {
            effect.run_revoke();
        }

        lock(&self.drain_state).effects = effects;
    }
}

impl Drop for EffectGroupInner {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[derive(Default)]
struct DrainState {
    effects: Vec<Effect>,
    in_flight: Option<InFlightCleanup>,
    failures: Vec<KernelError>,
}

struct InFlightCleanup {
    future: EffectCleanupFuture,
    lease: Option<Arc<LeaseState>>,
}

pub(crate) const fn plugin_state_for(state: EffectGroupState) -> PluginState {
    match state {
        EffectGroupState::Active => PluginState::Active,
        EffectGroupState::Revoking | EffectGroupState::Draining => PluginState::Unloading,
        EffectGroupState::Disposed => PluginState::Disposed,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
