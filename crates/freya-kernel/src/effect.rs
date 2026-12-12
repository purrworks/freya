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
//! Several drains may observe the same group concurrently. Exactly one of them
//! drives the cleanup callbacks; the others wait for that driver to finish and
//! then return an identical final [`DrainReport`]. If the driver is cancelled,
//! one of the waiting participants takes over. A concurrent call therefore
//! never reports an unfinished group as clean and never runs a cleanup twice.
//!
//! Drop is a safety net, not a substitute for drain. When the last handle to a
//! group is dropped without an explicit drain, the group still performs
//! synchronous revoke so registrations cannot remain silently visible.
//! Asynchronous cleanup cannot run from `Drop`; the caller that owns the group
//! is responsible for driving [`EffectGroup::drain`] to completion. Drain
//! deadlines and forced cancellation policy remain outside this crate; the
//! supervisor above the kernel owns the clock and cancels a
//! [`Cancellation`](crate::Cancellation) when its deadline expires.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use crate::cancel::Cancellation;
use crate::error::{KernelError, PanicStage};
use crate::id::{Generation, KernelName, OwnerId, PluginId};
use crate::lifecycle::PluginState;
use crate::service::LeaseState;
use crate::unwind::catch_sync;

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

    fn run_revoke(&mut self) -> bool {
        match self.revoke.take() {
            Some(revoke) => catch_sync(revoke).is_ok(),
            None => true,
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
/// for the group. A concurrent drain waits for the same completion and returns
/// an identical report rather than claiming that no cleanup was needed.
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

    /// Returns whether every cleanup succeeded.
    ///
    /// A concurrent caller receives the same final report as the driver, so a
    /// clean report never means that this particular caller executed the
    /// callbacks.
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

impl Clone for DrainReport {
    fn clone(&self) -> Self {
        Self {
            plugin: self.plugin.clone(),
            owner: self.owner,
            generation: self.generation,
            failures: self.failures.clone(),
        }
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
                next_waiter: AtomicU64::new(1),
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
    /// resumes from the same position. A concurrent drain waits for the same
    /// completion and returns the same final [`DrainReport`]; it never runs a
    /// cleanup callback a second time and never reports an unfinished group as
    /// clean.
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
    /// cleanups. A concurrent drain keeps waiting when another participant
    /// cancels, and one of the remaining participants continues the cleanup.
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
            return match self.completed_report() {
                Some(report) => DrainFuture::immediate(DrainOutcome::Completed(report)),
                None => {
                    let waiter_id = self.inner.next_waiter.fetch_add(1, Ordering::Relaxed);
                    let cancel_waiter = self.cancel_waiter_id(&cancellation);
                    DrainFuture {
                        state: DrainFutureState::Waiting {
                            group: self.clone(),
                            waiter_id,
                            cancellation,
                            cancel_waiter,
                            cancel_registered: false,
                        },
                    }
                }
            };
        }

        let cancel_waiter = self.cancel_waiter_id(&cancellation);
        match self.begin_running() {
            Some(report) => DrainFuture {
                state: DrainFutureState::Running {
                    group: self.clone(),
                    cancellation,
                    report,
                    cancel_waiter,
                    cancel_registered: false,
                },
            },
            None => {
                DrainFuture::immediate(DrainOutcome::Completed(self.completed_or_internal_report()))
            }
        }
    }

    fn cancel_waiter_id(&self, cancellation: &Option<Cancellation>) -> Option<u64> {
        cancellation.as_ref().map(Cancellation::waiter_id)
    }

    fn completed_report(&self) -> Option<DrainReport> {
        lock(&self.inner.drain_state).completed.clone()
    }

    fn completed_or_internal_report(&self) -> DrainReport {
        match self.completed_report() {
            Some(report) => report,
            None => {
                let mut report = DrainReport::new(
                    self.inner.plugin.clone(),
                    self.inner.owner,
                    self.inner.generation,
                );
                report.push_failure(KernelError::internal_state(
                    "a disposed effect group had no completion report",
                ));
                report
            }
        }
    }

    /// Claims the drain state for a driver that already owns the driver flag.
    ///
    /// Returns `None` when the group finished before the transition. The
    /// caller releases the driver flag through [`EffectGroup::completed_report`]
    /// handling; this method does it before returning.
    fn begin_running(&self) -> Option<DrainReport> {
        {
            let mut state = lock(&self.inner.state);
            match *state {
                EffectGroupState::Active | EffectGroupState::Revoking => {
                    *state = EffectGroupState::Draining;
                }
                EffectGroupState::Draining => {}
                EffectGroupState::Disposed => {
                    drop(state);
                    self.inner.driver.store(false, Ordering::Release);
                    return None;
                }
            }

            let mut drain_state = lock(&self.inner.drain_state);
            if drain_state.completed.is_some() {
                drop(drain_state);
                drop(state);
                self.inner.driver.store(false, Ordering::Release);
                return None;
            }

            let mut report = DrainReport::new(
                self.inner.plugin.clone(),
                self.inner.owner,
                self.inner.generation,
            );
            for failure in std::mem::take(&mut drain_state.failures) {
                report.push_failure(failure);
            }
            Some(report)
        }
    }

    /// Parks a waiting drain participant until the driver finishes or stops.
    ///
    /// Returns `false` when the state changed before the waker was stored; the
    /// caller then re-checks the group instead of sleeping through a lost
    /// wake.
    fn park_waiter(&self, waiter_id: u64, waker: &Waker) -> bool {
        let mut drain_state = lock(&self.inner.drain_state);
        if drain_state.completed.is_some() || !self.inner.driver.load(Ordering::Acquire) {
            return false;
        }
        let _previous = drain_state.waiters.insert(waiter_id, waker.clone());
        if !self.inner.driver.load(Ordering::Acquire) {
            let _removed = drain_state.waiters.remove(&waiter_id);
            return false;
        }
        true
    }

    fn remove_waiter(&self, waiter_id: u64) {
        let _removed = lock(&self.inner.drain_state).waiters.remove(&waiter_id);
    }

    fn complete_driver(&self, report: DrainReport) {
        let wakers = {
            let mut state = lock(&self.inner.state);
            let mut drain_state = lock(&self.inner.drain_state);
            *state = EffectGroupState::Disposed;
            drain_state.effects.clear();
            drain_state.in_flight = None;
            drain_state.completed = Some(report);
            self.inner.driver.store(false, Ordering::Release);
            std::mem::take(&mut drain_state.waiters)
                .into_values()
                .collect::<Vec<Waker>>()
        };
        for waker in wakers {
            waker.wake();
        }
    }

    fn cancel_driver(&self, failures: Vec<KernelError>) {
        let wakers = {
            let mut drain_state = lock(&self.inner.drain_state);
            drain_state.failures.extend(failures);
            self.inner.driver.store(false, Ordering::Release);
            std::mem::take(&mut drain_state.waiters)
                .into_values()
                .collect::<Vec<Waker>>()
        };
        for waker in wakers {
            waker.wake();
        }
    }

    /// Returns how many cleanups have not run yet, including an in-flight one.
    pub(crate) fn pending_cleanup_count(&self) -> usize {
        let drain_state = lock(&self.inner.drain_state);
        drain_state.effects.len() + usize::from(drain_state.in_flight.is_some())
    }

    pub(crate) fn pending_lease_count(&self) -> usize {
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
/// A future that did not acquire the driver role waits for the driver's final
/// report instead of claiming that the group was already clean.
pub struct DrainFuture {
    state: DrainFutureState,
}

enum DrainFutureState {
    Immediate(Option<DrainOutcome>),
    Running {
        group: EffectGroup,
        cancellation: Option<Cancellation>,
        report: DrainReport,
        cancel_waiter: Option<u64>,
        cancel_registered: bool,
    },
    Waiting {
        group: EffectGroup,
        waiter_id: u64,
        cancellation: Option<Cancellation>,
        cancel_waiter: Option<u64>,
        cancel_registered: bool,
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
            DrainFutureState::Running { cancellation, .. }
            | DrainFutureState::Waiting { cancellation, .. } => cancellation
                .as_ref()
                .map(Cancellation::is_cancelled)
                .unwrap_or(false),
        }
    }

    fn register_cancel_waker(&mut self, context: &mut Context<'_>) {
        match &mut self.state {
            DrainFutureState::Running {
                cancellation,
                cancel_waiter,
                cancel_registered,
                ..
            }
            | DrainFutureState::Waiting {
                cancellation,
                cancel_waiter,
                cancel_registered,
                ..
            } => {
                if let (Some(cancellation), Some(waiter_id)) =
                    (cancellation.as_ref(), cancel_waiter)
                {
                    cancellation.register_waker(*waiter_id, context.waker());
                    *cancel_registered = true;
                }
            }
            DrainFutureState::Immediate(_) => {}
        }
    }

    fn clear_cancel_waker(&mut self) {
        match &mut self.state {
            DrainFutureState::Running {
                cancellation,
                cancel_waiter,
                cancel_registered,
                ..
            }
            | DrainFutureState::Waiting {
                cancellation,
                cancel_waiter,
                cancel_registered,
                ..
            } => {
                if *cancel_registered {
                    *cancel_registered = false;
                    if let (Some(cancellation), Some(waiter_id)) =
                        (cancellation.as_ref(), cancel_waiter)
                    {
                        cancellation.remove_waker(*waiter_id);
                    }
                }
            }
            DrainFutureState::Immediate(_) => {}
        }
    }

    fn remove_wait_registrations(&mut self) {
        self.clear_cancel_waker();
        if let DrainFutureState::Waiting {
            group, waiter_id, ..
        } = &self.state
        {
            group.remove_waiter(*waiter_id);
        }
    }

    fn step_running(&mut self, context: &mut Context<'_>) -> DrainStep {
        let DrainFutureState::Running {
            group,
            cancellation,
            report,
            ..
        } = &mut self.state
        else {
            return DrainStep::Finished;
        };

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

    fn finish(&mut self) -> DrainOutcome {
        self.remove_wait_registrations();
        let DrainFutureState::Running {
            group,
            cancellation,
            report,
            ..
        } = &mut self.state
        else {
            return DrainOutcome::Cancelled { active_leases: 0 };
        };

        let cancelled = cancellation
            .as_ref()
            .map(Cancellation::is_cancelled)
            .unwrap_or(false);
        if cancelled {
            let failures = report.take_failures();
            group.cancel_driver(failures);
            let active_leases = group.pending_lease_count();
            return DrainOutcome::Cancelled { active_leases };
        }

        let final_report = std::mem::replace(
            report,
            DrainReport::new(
                group.inner.plugin.clone(),
                group.inner.owner,
                group.inner.generation,
            ),
        );
        group.complete_driver(final_report.clone());
        DrainOutcome::Completed(final_report)
    }

    /// Tries to become the driver after another participant stopped.
    ///
    /// Returns `Some(Some(report))` when the transition to running succeeded,
    /// `Some(None)` when the group finished first, and `None` when another
    /// participant still owns the driver role.
    fn try_take_over(group: &EffectGroup) -> Option<Option<DrainReport>> {
        if group
            .inner
            .driver
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        Some(group.begin_running())
    }
}

impl Future for DrainFuture {
    type Output = DrainOutcome;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<DrainOutcome> {
        let this = self.get_mut();

        loop {
            match &mut this.state {
                DrainFutureState::Immediate(outcome) => {
                    return match outcome.take() {
                        Some(outcome) => Poll::Ready(outcome),
                        None => Poll::Ready(DrainOutcome::Cancelled { active_leases: 0 }),
                    };
                }
                DrainFutureState::Waiting { .. } => {
                    if this.is_cancelled() {
                        this.remove_wait_registrations();
                        let active_leases = match &this.state {
                            DrainFutureState::Waiting { group, .. } => group.pending_lease_count(),
                            _ => 0,
                        };
                        this.clear_cancel_waker();
                        this.state = DrainFutureState::Immediate(None);
                        return Poll::Ready(DrainOutcome::Cancelled { active_leases });
                    }

                    let completed = match &this.state {
                        DrainFutureState::Waiting { group, .. } => group.completed_report(),
                        _ => None,
                    };
                    if let Some(report) = completed {
                        this.remove_wait_registrations();
                        this.state = DrainFutureState::Immediate(None);
                        return Poll::Ready(DrainOutcome::Completed(report));
                    }

                    let take_over = match &this.state {
                        DrainFutureState::Waiting { group, .. } => Self::try_take_over(group),
                        _ => None,
                    };
                    match take_over {
                        Some(Some(report)) => {
                            let DrainFutureState::Waiting {
                                group,
                                cancellation,
                                cancel_waiter,
                                cancel_registered,
                                ..
                            } = &mut this.state
                            else {
                                continue;
                            };
                            let group = group.clone();
                            let cancellation = cancellation.clone();
                            let cancel_waiter = *cancel_waiter;
                            let cancel_registered = *cancel_registered;
                            if let DrainFutureState::Waiting { waiter_id, .. } = &this.state {
                                group.remove_waiter(*waiter_id);
                            }
                            this.state = DrainFutureState::Running {
                                group,
                                cancellation,
                                report,
                                cancel_waiter,
                                cancel_registered,
                            };
                            continue;
                        }
                        Some(None) => {
                            let report = match &this.state {
                                DrainFutureState::Waiting { group, .. } => {
                                    group.completed_or_internal_report()
                                }
                                _ => continue,
                            };
                            this.remove_wait_registrations();
                            this.state = DrainFutureState::Immediate(None);
                            return Poll::Ready(DrainOutcome::Completed(report));
                        }
                        None => {}
                    }

                    let parked = match &this.state {
                        DrainFutureState::Waiting {
                            group, waiter_id, ..
                        } => group.park_waiter(*waiter_id, context.waker()),
                        _ => false,
                    };
                    if parked {
                        this.register_cancel_waker(context);
                        if this.is_cancelled() {
                            this.remove_wait_registrations();
                            let active_leases = match &this.state {
                                DrainFutureState::Waiting { group, .. } => {
                                    group.pending_lease_count()
                                }
                                _ => 0,
                            };
                            this.clear_cancel_waker();
                            this.state = DrainFutureState::Immediate(None);
                            return Poll::Ready(DrainOutcome::Cancelled { active_leases });
                        }
                        return Poll::Pending;
                    }
                    continue;
                }
                DrainFutureState::Running { .. } => {
                    if this.is_cancelled() {
                        let outcome = this.finish();
                        this.state = DrainFutureState::Immediate(None);
                        return Poll::Ready(outcome);
                    }

                    match this.step_running(context) {
                        DrainStep::Progress => {
                            this.clear_cancel_waker();
                        }
                        DrainStep::Waiting => {
                            this.register_cancel_waker(context);
                            if this.is_cancelled() {
                                let outcome = this.finish();
                                this.state = DrainFutureState::Immediate(None);
                                return Poll::Ready(outcome);
                            }
                            return Poll::Pending;
                        }
                        DrainStep::Cancelled | DrainStep::Finished => {
                            let outcome = this.finish();
                            this.state = DrainFutureState::Immediate(None);
                            return Poll::Ready(outcome);
                        }
                    }
                }
            }
        }
    }
}

impl Drop for DrainFuture {
    fn drop(&mut self) {
        self.remove_wait_registrations();
        if let DrainFutureState::Running { group, report, .. } = &mut self.state {
            let failures = report.take_failures();
            group.cancel_driver(failures);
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
            DrainFutureState::Waiting { group, .. } => formatter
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
    next_waiter: AtomicU64,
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
        let mut failures = Vec::new();
        for effect in &mut effects {
            if !effect.run_revoke() {
                // The payload is discarded by `catch_sync`; the report only
                // keeps the plugin arrival point and stage.
                failures.push(KernelError::plugin_panicked(
                    self.plugin.clone(),
                    self.generation,
                    PanicStage::Revoke,
                ));
            }
        }

        let mut drain_state = lock(&self.drain_state);
        drain_state.failures.extend(failures);
        drain_state.effects = effects;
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
    completed: Option<DrainReport>,
    waiters: BTreeMap<u64, Waker>,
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
