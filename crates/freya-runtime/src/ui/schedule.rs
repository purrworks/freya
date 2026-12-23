//! Render scheduling skeleton for per-instance semantic UI contributions.
//!
//! [`UiRenderScheduler`] owns one [`UiStateStore`], and for a coordinated app
//! instance also the live [`UiActionBindings`] table, and drives view refreshes
//! through either a fakeable [`UiViewProvider`] or the runtime UI coordinator's
//! Lua render task. The scheduler is runtime-owned: a frontend only consumes
//! owned [`UiSnapshot`] values, never a scheduler, a store, a binding table or
//! a provider. It contains no Rune, DOM, GPU, window or Lua state
//! type, so the same scheduling rules fence Lua view callbacks running on a
//! realm owner thread.
//!
//! Scheduling rules:
//!
//! - A registered contribution is dirty until a current render publishes its
//!   tree. Repeated [`UiRenderScheduler::mark_dirty`] requests coalesce: while
//!   one render is in flight, any number of invalidations advance the view's
//!   generation fence and leave one pending latest-generation render, never a
//!   per-view queue.
//! - At most one render is in flight per contribution. A contribution that is
//!   removed and registered again still waits for its already running render
//!   to complete before a new render starts.
//! - Every registration, replacement and invalidation advances a monotonic
//!   [`UiRenderGeneration`]. A completed render publishes only while its job
//!   still owns the in-flight slot and its generation equals the
//!   contribution's current generation. Stale results and results for removed
//!   contributions are discarded without touching the store.
//! - A successful current render publishes the provider's already validated
//!   [`UiTree`] through [`UiStateStore::publish`], which clears the dirty mark
//!   and advances the snapshot revision. A coordinated Lua render validates
//!   the returned [`HostValue`] fail-closed, binds fresh action tokens to the
//!   exact next revision and refreshes peer committed views' tokens in the same
//!   atomic commit. A failed render leaves the last committed tree in place
//!   and records a [`UiRenderFailure`] diagnostic. The dirty mark remains, but
//!   the failed generation is not retried automatically; a later
//!   [`UiRenderScheduler::mark_dirty`] (the explicit retry path) or a
//!   replacement advances the fence and makes the view runnable again. That
//!   keeps a failing provider from causing a tight retry loop.
//! - Snapshot revision changes wake every waiter through a Tokio watch channel
//!   whose value advances monotonically after each store commit. Waiters
//!   re-check the authoritative revision under the state mutex before parking,
//!   so a commit cannot be lost between the check and the wait; no waiter polls
//!   and the scheduler holds its state lock neither across `.await` nor while
//!   waking waiters.
//!
//! Concurrency and lock ownership:
//!
//! All mutable scheduling state and the [`UiStateStore`] live behind one
//! `std::sync::Mutex` in an `Arc`. Methods lock only for the synchronous
//! state transition, clone or construct the owned value they need and release
//! the lock before returning; [`UiRenderScheduler::render_job`],
//! [`UiRenderScheduler::run_once`] and [`UiRenderScheduler::run_until_idle`]
//! call [`UiViewProvider::render`] and await it with the lock released.
//! `UiRenderScheduler` is `Clone` and `Send + Sync`, so several worker tasks
//! may pull jobs with [`UiRenderScheduler::next_job`] and complete them with
//! [`UiRenderScheduler::complete`]. Every job acquired from `next_job` must be
//! completed; an abandoned job keeps its contribution's single in-flight slot
//! occupied.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use freya_kernel::{Generation, PluginId, ScopeId};
use freya_lua_host::HostValue;
use tokio::sync::watch;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;
use crate::ui::{
    UiActionBinding, UiActionBindings, UiAssetStore, UiContributionId, UiLimits, UiSlot,
    UiSnapshot, UiStateStore, UiTree, UiViewSnapshot,
};

/// Monotonic render fence for one UI view contribution.
///
/// The scheduler issues a fresh generation whenever a contribution is
/// registered or replaced, invalidated, or registered again after removal.
/// The generation travels with a [`UiRenderJob`] and reaches the provider in
/// [`UiRenderRequest`]. A render result is published only while the
/// contribution's current generation still equals the job's generation, so a
/// result produced before a newer invalidation or replacement can never reach
/// the committed snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UiRenderGeneration(u64);

impl UiRenderGeneration {
    /// Returns the generation as its raw monotonic counter value.
    pub const fn value(self) -> u64 {
        self.0
    }

    /// Creates a render generation token for downstream adapter tests.
    ///
    /// Available only with the off-by-default `test-support` Cargo feature or
    /// inside `freya-runtime` unit tests.
    #[cfg(any(test, feature = "test-support"))]
    pub const fn for_test(raw: u64) -> Self {
        Self(raw)
    }
}

/// One render request handed to a [`UiViewProvider`].
///
/// The request carries the contribution to render and the fence generation the
/// render was scheduled for. A provider may use the generation for diagnostics
/// or early cancellation; the scheduler still fences the returned result
/// after the render future completes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiRenderRequest {
    contribution_id: UiContributionId,
    generation: UiRenderGeneration,
}

impl UiRenderRequest {
    /// Returns the contribution the provider must render.
    pub fn contribution_id(&self) -> &UiContributionId {
        &self.contribution_id
    }

    /// Returns the generation fence the render was scheduled for.
    pub const fn generation(&self) -> UiRenderGeneration {
        self.generation
    }
}

/// Asynchronous source of validated semantic view trees.
///
/// Standalone schedulers and tests use this seam with a fakeable provider;
/// live app instances drive the same scheduler through the coordinator's Lua
/// render task instead. `render` must return an already validated [`UiTree`];
/// it is called with the scheduler's lock released and must not call back into
/// the scheduler to complete the same job. The scheduler allows at most one
/// in-flight render per contribution.
#[async_trait]
pub trait UiViewProvider: Send + Sync {
    /// Renders the current semantic tree for one view contribution.
    async fn render(&self, request: UiRenderRequest) -> Result<UiTree, RuntimeError>;
}

/// Registration metadata for one view contribution in a scheduler.
///
/// The scheduler uses the authorized slot and optional title when a provider
/// tree is published as a [`UiViewSnapshot`]. Registering the same
/// contribution id again replaces the metadata, advances the generation fence
/// and schedules a render; the previously committed tree stays visible until
/// that render publishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiViewRegistration {
    contribution_id: UiContributionId,
    slot: UiSlot,
    title: Option<String>,
}

impl UiViewRegistration {
    /// Creates registration metadata for one view contribution.
    pub fn new(contribution_id: UiContributionId, slot: UiSlot, title: Option<String>) -> Self {
        Self {
            contribution_id,
            slot,
            title,
        }
    }

    /// Returns the contribution identity being registered.
    pub fn contribution_id(&self) -> &UiContributionId {
        &self.contribution_id
    }

    /// Returns the authorized slot the view renders in.
    pub const fn slot(&self) -> UiSlot {
        self.slot
    }

    /// Returns the optional view title.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }
}

/// A scheduled render whose result has not been completed yet.
///
/// Only [`UiRenderScheduler::next_job`] creates a job. Completing the job with
/// [`UiRenderScheduler::complete`] or [`UiRenderScheduler::render_job`] proves
/// which contribution and generation the result belongs to. While the job is
/// outstanding, the contribution has one in-flight render and no further
/// render starts for it.
#[derive(Debug, PartialEq, Eq)]
pub struct UiRenderJob {
    contribution_id: UiContributionId,
    generation: UiRenderGeneration,
}

impl UiRenderJob {
    /// Returns the contribution this job renders.
    pub fn contribution_id(&self) -> &UiContributionId {
        &self.contribution_id
    }

    /// Returns the generation fence captured when the job was scheduled.
    pub const fn generation(&self) -> UiRenderGeneration {
        self.generation
    }

    /// Builds the request to hand to a [`UiViewProvider`].
    pub fn request(&self) -> UiRenderRequest {
        UiRenderRequest {
            contribution_id: self.contribution_id.clone(),
            generation: self.generation,
        }
    }
}

/// Diagnostic for the last failed render of one view contribution.
///
/// A failure never replaces the last committed tree. The diagnostic records
/// the contribution, the generation fence that failed and the provider's
/// structured [`RuntimeError`] for later supervisor or UI reporting. It stays
/// recorded until a render succeeds, the contribution is replaced or it is
/// removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiRenderFailure {
    contribution_id: UiContributionId,
    generation: UiRenderGeneration,
    error: RuntimeError,
}

impl UiRenderFailure {
    /// Creates a render-failure diagnostic for downstream adapter tests.
    ///
    /// Available only with the off-by-default `test-support` Cargo feature or
    /// inside `freya-runtime` unit tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(
        contribution_id: UiContributionId,
        generation: UiRenderGeneration,
        error: RuntimeError,
    ) -> Self {
        Self {
            contribution_id,
            generation,
            error,
        }
    }

    /// Returns the contribution whose render failed.
    pub fn contribution_id(&self) -> &UiContributionId {
        &self.contribution_id
    }

    /// Returns the generation fence that failed.
    pub const fn generation(&self) -> UiRenderGeneration {
        self.generation
    }

    /// Returns the structured provider failure.
    pub fn error(&self) -> &RuntimeError {
        &self.error
    }
}

/// What happened when a scheduled render completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiRenderOutcome {
    /// The current render published its tree and advanced the snapshot revision.
    Published {
        /// The committed snapshot revision produced by the publication.
        revision: u64,
    },
    /// The provider failed; the last committed tree stayed in place and the
    /// failure diagnostic was recorded. The failed generation is not retried
    /// automatically.
    Failed(UiRenderFailure),
    /// The result was discarded because a newer generation or replacement
    /// fenced the job, or because the job no longer owned its in-flight slot.
    DiscardedStale,
    /// The result was discarded because the contribution was removed while the
    /// render was in flight.
    DiscardedRemoved,
}

/// Kernel activation identity that authorizes tokens issued for one Lua view.
///
/// The runtime stores one issuer with each coordinated view so a completed
/// host-value render can bind fresh [`UiActionToken`](crate::UiActionToken)s
/// to the exact app instance, kernel scope, plugin identity and activation
/// generation that rendered the tree. The declared action names fence the
/// tree: a view callback may only reference actions its activation registered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UiActionIssuer {
    scope_id: ScopeId,
    plugin_id: PluginId,
    generation: Generation,
    declared_actions: BTreeSet<String>,
}

impl UiActionIssuer {
    /// Creates the issuer metadata for one view activation.
    pub(crate) fn new(
        scope_id: ScopeId,
        plugin_id: PluginId,
        generation: Generation,
        declared_actions: BTreeSet<String>,
    ) -> Self {
        Self {
            scope_id,
            plugin_id,
            generation,
            declared_actions,
        }
    }
}

/// Runtime-owned render scheduler for one app instance.
///
/// The scheduler owns one [`UiStateStore`] and, for a Lua-backed instance, the
/// [`UiActionBindings`] table for that same store. It never exposes either
/// directly; frontends consume the owned snapshots returned by
/// [`UiRenderScheduler::snapshot`] and [`UiRenderScheduler::wait_for_revision`].
/// A standalone scheduler is constructed with a [`UiViewProvider`] and its
/// public behavior is unchanged; a coordinated instance additionally uses the
/// crate-private host-value completion path so token issuance, peer-view token
/// refresh and snapshot publication commit atomically under one lock. See the
/// module documentation for the scheduling, fencing and locking rules.
#[derive(Clone)]
pub struct UiRenderScheduler {
    instance_id: AppInstanceId,
    provider: Option<Arc<dyn UiViewProvider>>,
    shared: Arc<SchedulerShared>,
}

struct SchedulerShared {
    state: Mutex<SchedulerState>,
    revision_changed: watch::Sender<u64>,
}

impl SchedulerShared {
    fn notify_revision(&self, revision: u64) {
        let _modified = self.revision_changed.send_if_modified(|latest| {
            if revision > *latest {
                *latest = revision;
                true
            } else {
                false
            }
        });
    }
}

struct SchedulerState {
    store: UiStateStore,
    bindings: UiActionBindings,
    views: BTreeMap<UiContributionId, ViewSchedule>,
    in_flight: BTreeMap<UiContributionId, UiRenderGeneration>,
    next_generation: u64,
    activity_epoch: u64,
}

struct ViewSchedule {
    slot: UiSlot,
    title: Option<String>,
    generation: UiRenderGeneration,
    failure: Option<UiRenderFailure>,
    issuer: Option<UiActionIssuer>,
}

impl SchedulerState {
    fn new(instance_id: AppInstanceId) -> Self {
        Self {
            store: UiStateStore::new(instance_id),
            bindings: UiActionBindings::new(),
            views: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            next_generation: 1,
            activity_epoch: 0,
        }
    }

    fn allocate_generation(&mut self) -> UiRenderGeneration {
        let generation = UiRenderGeneration(self.next_generation);
        self.next_generation += 1;
        generation
    }

    fn bump_activity(&mut self) -> u64 {
        self.activity_epoch += 1;
        self.activity_epoch
    }

    fn is_runnable(&self, contribution_id: &UiContributionId, view: &ViewSchedule) -> bool {
        if self.in_flight.contains_key(contribution_id) {
            return false;
        }
        if !self.store.is_dirty(contribution_id) {
            return false;
        }
        view.failure.as_ref().map(|failure| failure.generation) != Some(view.generation)
    }
}

impl UiRenderScheduler {
    /// Creates an empty scheduler for one app instance.
    ///
    /// The initial snapshot revision is zero and the provider is the only
    /// source of rendered view trees.
    pub fn new(instance_id: AppInstanceId, provider: Arc<dyn UiViewProvider>) -> Self {
        Self::assemble(instance_id, Some(provider))
    }

    /// Creates a scheduler whose jobs are rendered through the runtime's Lua
    /// coordinator rather than a [`UiViewProvider`].
    pub(crate) fn new_coordinated(instance_id: AppInstanceId) -> Self {
        Self::assemble(instance_id, None)
    }

    fn assemble(instance_id: AppInstanceId, provider: Option<Arc<dyn UiViewProvider>>) -> Self {
        let (revision_changed, _receiver) = watch::channel(0);
        Self {
            instance_id: instance_id.clone(),
            provider,
            shared: Arc::new(SchedulerShared {
                state: Mutex::new(SchedulerState::new(instance_id)),
                revision_changed,
            }),
        }
    }

    /// Returns the app instance that owns the scheduler.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the current committed snapshot revision.
    pub fn revision(&self) -> u64 {
        lock(&self.shared.state).store.revision()
    }

    /// Returns an owned snapshot of the current committed views.
    pub fn snapshot(&self) -> UiSnapshot {
        lock(&self.shared.state).store.snapshot()
    }

    /// Registers or replaces one view contribution and schedules its render.
    ///
    /// Registration advances the generation fence, clears any previous failure
    /// diagnostic for the contribution and marks it dirty so the next
    /// scheduler turn renders it. Replacing a registered contribution updates
    /// its slot and title metadata while leaving the previously committed tree
    /// visible until a current render publishes. An in-flight render for the
    /// same contribution is fenced and still occupies the single in-flight
    /// slot until it completes.
    pub fn register_view(&self, registration: UiViewRegistration) -> UiRenderGeneration {
        self.register_view_inner(registration, None)
    }

    /// Registers or replaces one coordinated Lua view with its token issuer.
    pub(crate) fn register_coordinated_view(
        &self,
        registration: UiViewRegistration,
        issuer: UiActionIssuer,
    ) -> UiRenderGeneration {
        self.register_view_inner(registration, Some(issuer))
    }

    fn register_view_inner(
        &self,
        registration: UiViewRegistration,
        issuer: Option<UiActionIssuer>,
    ) -> UiRenderGeneration {
        let mut state = lock(&self.shared.state);
        let generation = state.allocate_generation();
        let _epoch = state.bump_activity();
        let contribution_id = registration.contribution_id;
        let view = ViewSchedule {
            slot: registration.slot,
            title: registration.title,
            generation,
            failure: None,
            issuer,
        };
        let _previous = state.views.insert(contribution_id.clone(), view);
        state.store.mark_dirty(&contribution_id);
        generation
    }

    /// Requests a refresh of one registered view contribution.
    ///
    /// This is the coalescing invalidation path and the explicit retry path
    /// after a failed generation. Each request advances the contribution's
    /// generation fence, so a render already in flight for an older generation
    /// is discarded and any number of requests while that render is in flight
    /// collapse into one pending render at the latest generation. A request
    /// for an unregistered or removed contribution is ignored and returns
    /// `false`.
    pub fn mark_dirty(&self, contribution_id: &UiContributionId) -> bool {
        self.mark_dirty_epoch(contribution_id).is_some()
    }

    /// Requests a refresh and returns the new activity epoch for drain waits.
    ///
    /// Returns `None` when the contribution is not registered.
    pub(crate) fn mark_dirty_epoch(&self, contribution_id: &UiContributionId) -> Option<u64> {
        let mut state = lock(&self.shared.state);
        if !state.views.contains_key(contribution_id) {
            return None;
        }
        let generation = state.allocate_generation();
        if let Some(view) = state.views.get_mut(contribution_id) {
            view.generation = generation;
        }
        state.store.mark_dirty(contribution_id);
        Some(state.bump_activity())
    }

    /// Removes one view contribution and its committed tree.
    ///
    /// The schedule metadata, dirty mark and any failure diagnostic are
    /// dropped. A committed view is removed from the store, which advances the
    /// snapshot revision, wakes revision waiters and returns the new revision;
    /// removing an uncommitted or absent contribution returns `None` without
    /// changing the revision. An already in-flight render still occupies the
    /// contribution's single in-flight slot until it completes and is then
    /// discarded because the contribution is gone.
    pub fn remove_view(&self, contribution_id: &UiContributionId) -> Option<u64> {
        let revision = {
            let mut state = lock(&self.shared.state);
            let _removed_view = state.views.remove(contribution_id);
            let _epoch = state.bump_activity();
            let committed = state.store.contains_view(contribution_id);
            if committed {
                let next_revision = state.store.revision() + 1;
                let mut next_bindings = state.bindings.clone();
                let _revoked = next_bindings.revoke_contribution(contribution_id);
                let refreshed = refresh_peer_views(
                    &state,
                    &mut next_bindings,
                    next_revision,
                    Some(contribution_id),
                );
                let revision = state.store.remove_with_refresh(contribution_id, refreshed);
                if revision.is_some() {
                    state.bindings = next_bindings;
                }
                revision
            } else {
                let _revoked = state.bindings.revoke_contribution(contribution_id);
                state.store.remove(contribution_id)
            }
        };
        if let Some(revision) = revision {
            self.shared.notify_revision(revision);
        }
        revision
    }

    /// Removes every view contribution and committed view.
    ///
    /// Clearing drops all schedule metadata, dirty marks and diagnostics. The
    /// store removes its committed views in one monotonic commit, which wakes
    /// revision waiters and returns the new revision; clearing an empty store
    /// returns `None` and does not wake waiters. In-flight renders finish and
    /// are discarded.
    pub fn clear(&self) -> Option<u64> {
        let revision = {
            let mut state = lock(&self.shared.state);
            state.views.clear();
            let _cleared_bindings = state.bindings.clear();
            let _epoch = state.bump_activity();
            state.store.clear()
        };
        if let Some(revision) = revision {
            self.shared.notify_revision(revision);
        }
        revision
    }

    /// Returns whether a contribution is currently marked dirty.
    pub fn is_dirty(&self, contribution_id: &UiContributionId) -> bool {
        lock(&self.shared.state).store.is_dirty(contribution_id)
    }

    /// Returns whether a render is currently in flight for a contribution.
    pub fn is_in_flight(&self, contribution_id: &UiContributionId) -> bool {
        lock(&self.shared.state)
            .in_flight
            .contains_key(contribution_id)
    }

    /// Returns whether no render is in flight and no view can start now.
    ///
    /// A failed generation that stays dirty is not runnable until a new
    /// [`UiRenderScheduler::mark_dirty`] request or replacement advances its
    /// generation, so a scheduler with only that failed view is idle.
    pub fn is_idle(&self) -> bool {
        let state = lock(&self.shared.state);
        if !state.in_flight.is_empty() {
            return false;
        }
        !state
            .views
            .iter()
            .any(|(contribution_id, view)| state.is_runnable(contribution_id, view))
    }

    /// Returns the recorded failure diagnostic for one contribution.
    pub fn render_failure(&self, contribution_id: &UiContributionId) -> Option<UiRenderFailure> {
        lock(&self.shared.state)
            .views
            .get(contribution_id)
            .and_then(|view| view.failure.clone())
    }

    /// Returns every recorded failure diagnostic in contribution id order.
    pub fn render_failures(&self) -> Vec<UiRenderFailure> {
        lock(&self.shared.state)
            .views
            .values()
            .filter_map(|view| view.failure.clone())
            .collect()
    }

    /// Schedules the next runnable render and marks it in flight.
    ///
    /// Runnable views are selected in ascending contribution id order. A view
    /// is runnable when it is registered, dirty, has no render in flight and
    /// has no failure recorded for its current generation. The returned job
    /// must be completed through [`UiRenderScheduler::complete`] or
    /// [`UiRenderScheduler::render_job`].
    pub fn next_job(&self) -> Option<UiRenderJob> {
        let mut state = lock(&self.shared.state);
        let mut next = None;
        for (contribution_id, view) in &state.views {
            if state.is_runnable(contribution_id, view) {
                next = Some((contribution_id.clone(), view.generation));
                break;
            }
        }
        let (contribution_id, generation) = next?;
        let _replaced = state.in_flight.insert(contribution_id.clone(), generation);
        Some(UiRenderJob {
            contribution_id,
            generation,
        })
    }

    /// Completes an in-flight job with its provider result.
    ///
    /// The job must still own the contribution's in-flight slot and its
    /// generation must still be current. A stale result or a result for a
    /// removed contribution changes nothing and is reported as
    /// [`UiRenderOutcome::DiscardedStale`] or
    /// [`UiRenderOutcome::DiscardedRemoved`]. A current success publishes the
    /// tree, clears the dirty mark and failure diagnostic, advances the
    /// snapshot revision and wakes revision waiters. A current failure keeps
    /// the last committed tree and records the failure diagnostic without
    /// clearing the dirty mark. This standalone path publishes an already
    /// tokenized tree as-is; a coordinated app instance completes Lua renders
    /// through the host-value path so token issuance, peer-view token refresh
    /// and publication commit together.
    pub fn complete(
        &self,
        job: UiRenderJob,
        result: Result<UiTree, RuntimeError>,
    ) -> UiRenderOutcome {
        let outcome = {
            let mut state = lock(&self.shared.state);
            let UiRenderJob {
                contribution_id,
                generation,
            } = job;
            if state.in_flight.get(&contribution_id) != Some(&generation) {
                return UiRenderOutcome::DiscardedStale;
            }
            let _removed = state.in_flight.remove(&contribution_id);
            let (slot, title, current_generation) = match state.views.get(&contribution_id) {
                Some(view) => (view.slot, view.title.clone(), view.generation),
                None => return UiRenderOutcome::DiscardedRemoved,
            };
            if current_generation != generation {
                return UiRenderOutcome::DiscardedStale;
            }
            match result {
                Ok(tree) => {
                    if let Some(view) = state.views.get_mut(&contribution_id) {
                        view.failure = None;
                    }
                    let snapshot = UiViewSnapshot::new(contribution_id.clone(), slot, title, tree);
                    let revision = state.store.publish(snapshot);
                    UiRenderOutcome::Published { revision }
                }
                Err(error) => {
                    let failure = UiRenderFailure {
                        contribution_id: contribution_id.clone(),
                        generation,
                        error,
                    };
                    if let Some(view) = state.views.get_mut(&contribution_id) {
                        view.failure = Some(failure.clone());
                    }
                    UiRenderOutcome::Failed(failure)
                }
            }
        };
        if let UiRenderOutcome::Published { revision } = &outcome {
            self.shared.notify_revision(*revision);
        }
        outcome
    }

    /// Renders an already scheduled job with the scheduler's provider.
    ///
    /// The provider future is awaited with the state lock released and the
    /// result is then passed to [`UiRenderScheduler::complete`].
    pub async fn render_job(&self, job: UiRenderJob) -> UiRenderOutcome {
        let result = match &self.provider {
            Some(provider) => provider.render(job.request()).await,
            None => Err(RuntimeError::new(
                RuntimeErrorCode::ProviderFailed,
                "the scheduler has no view provider",
            )),
        };
        self.complete(job, result)
    }

    /// Schedules and renders one runnable view, if any.
    ///
    /// Returns `None` when no view is runnable. The provider future is awaited
    /// with the state lock released.
    pub async fn run_once(&self) -> Option<UiRenderOutcome> {
        let job = self.next_job()?;
        Some(self.render_job(job).await)
    }

    /// Renders runnable views until no job can start now.
    ///
    /// A failed generation is not retried until a new invalidation or
    /// replacement advances its fence, so a failing provider cannot make this
    /// loop spin. Outcomes are returned in scheduling order.
    pub async fn run_until_idle(&self) -> Vec<UiRenderOutcome> {
        let mut outcomes = Vec::new();
        while let Some(outcome) = self.run_once().await {
            outcomes.push(outcome);
        }
        outcomes
    }

    /// Waits for a committed snapshot whose revision is newer than `after`.
    ///
    /// If the store already has a revision greater than `after`, the current
    /// snapshot is returned immediately on the first poll. Otherwise the
    /// waiter sleeps until a publication, removal or clear advances the
    /// revision beyond `after`, then returns that owned snapshot. Multiple
    /// concurrent waiters are all woken by the same revision change; no
    /// waiter polls and the scheduler lock is never held while waiting.
    pub async fn wait_for_revision(&self, after: u64) -> UiSnapshot {
        let mut receiver = self.shared.revision_changed.subscribe();
        loop {
            if let Some(snapshot) = self.snapshot_if_newer(after) {
                return snapshot;
            }
            if receiver.changed().await.is_err() {
                return self.snapshot();
            }
        }
    }

    fn snapshot_if_newer(&self, after: u64) -> Option<UiSnapshot> {
        let state = lock(&self.shared.state);
        if state.store.revision() > after {
            Some(state.store.snapshot())
        } else {
            None
        }
    }

    /// Subscribes to committed snapshot revision changes.
    pub(crate) fn subscribe_revision(&self) -> watch::Receiver<u64> {
        self.shared.revision_changed.subscribe()
    }

    /// Wakes every revision waiter without changing the revision.
    ///
    /// Instance stop uses this when the committed store was already empty so
    /// parked waiters re-check stop state and return `INSTANCE_STOPPED`
    /// instead of waiting for a commit that will never happen.
    pub(crate) fn wake_revision_waiters(&self) {
        let revision = self.revision();
        let _previous = self.shared.revision_changed.send_replace(revision);
    }

    /// Returns the current schedule activity epoch.
    pub(crate) fn activity_epoch(&self) -> u64 {
        lock(&self.shared.state).activity_epoch
    }

    /// Records the settled activity epoch when no render is in flight or
    /// runnable and returns it. Returns `None` while work remains.
    pub(crate) fn settle_if_idle(&self) -> Option<u64> {
        let state = lock(&self.shared.state);
        if !state.in_flight.is_empty() {
            return None;
        }
        if state
            .views
            .iter()
            .any(|(contribution_id, view)| state.is_runnable(contribution_id, view))
        {
            return None;
        }
        Some(state.activity_epoch)
    }

    /// Revokes every live action binding issued by one plugin activation
    /// generation.
    ///
    /// A reload release revokes the superseded generation's bindings
    /// immediately, even while the last committed tree of a superseded
    /// contribution keeps serving until the replacement render publishes. The
    /// returned count is the number of live bindings removed; repeated
    /// revocation is idempotent.
    pub(crate) fn revoke_activation_bindings(
        &self,
        plugin_id: &PluginId,
        generation: Generation,
    ) -> usize {
        let mut state = lock(&self.shared.state);
        state.bindings.revoke_activation(plugin_id, generation)
    }

    /// Authorizes one opaque action token against the committed revision.
    pub(crate) fn authorize_action(
        &self,
        token: crate::ui::UiActionToken,
    ) -> Result<UiActionBinding, RuntimeError> {
        let state = lock(&self.shared.state);
        state
            .bindings
            .authorize(token, &self.instance_id, state.store.revision())
    }

    /// Returns whether the binding table currently holds `token`.
    pub(crate) fn contains_action_token(&self, token: crate::ui::UiActionToken) -> bool {
        lock(&self.shared.state).bindings.contains(token)
    }

    /// Completes an in-flight coordinated Lua view render from a raw host
    /// value tree.
    ///
    /// The job fencing rules match [`UiRenderScheduler::complete`]. A current
    /// success validates the returned [`HostValue`] through
    /// [`UiTree::from_host_value`], issues fresh action tokens bound to the
    /// exact next snapshot revision while refreshing every peer committed
    /// view's tokens to that same revision, then commits the new tree and
    /// binding table atomically through the one store lock. A validation or
    /// provider failure keeps the last committed tree, records the diagnostic
    /// and leaves the revision and binding table untouched.
    pub(crate) fn complete_host_value(
        &self,
        job: UiRenderJob,
        result: Result<HostValue, RuntimeError>,
        limits: &UiLimits,
        assets: &UiAssetStore,
    ) -> UiRenderOutcome {
        let outcome = {
            let mut state = lock(&self.shared.state);
            let UiRenderJob {
                contribution_id,
                generation,
            } = job;
            if state.in_flight.get(&contribution_id) != Some(&generation) {
                return UiRenderOutcome::DiscardedStale;
            }
            let _removed = state.in_flight.remove(&contribution_id);
            let (slot, title, current_generation, issuer) = match state.views.get(&contribution_id)
            {
                Some(view) => (
                    view.slot,
                    view.title.clone(),
                    view.generation,
                    view.issuer.clone(),
                ),
                None => return UiRenderOutcome::DiscardedRemoved,
            };
            if current_generation != generation {
                return UiRenderOutcome::DiscardedStale;
            }
            match result {
                Err(error) => {
                    let failure = UiRenderFailure {
                        contribution_id: contribution_id.clone(),
                        generation,
                        error,
                    };
                    if let Some(view) = state.views.get_mut(&contribution_id) {
                        view.failure = Some(failure.clone());
                    }
                    UiRenderOutcome::Failed(failure)
                }
                Ok(value) => match issuer {
                    None => {
                        let error = RuntimeError::new(
                            RuntimeErrorCode::ProviderFailed,
                            format!(
                                "the view `{contribution_id}` has no coordinated Lua render binding"
                            ),
                        );
                        let failure = UiRenderFailure {
                            contribution_id: contribution_id.clone(),
                            generation,
                            error,
                        };
                        if let Some(view) = state.views.get_mut(&contribution_id) {
                            view.failure = Some(failure.clone());
                        }
                        UiRenderOutcome::Failed(failure)
                    }
                    Some(issuer) => {
                        let next_revision = state.store.revision() + 1;
                        let mut next_bindings = state.bindings.clone();
                        let _revoked = next_bindings.revoke_contribution(&contribution_id);
                        let instance_id = self.instance_id.clone();
                        let contribution = contribution_id.clone();
                        let asset_instance = self.instance_id.clone();
                        let asset_scope = issuer.scope_id;
                        let asset_plugin = issuer.plugin_id.clone();
                        let asset_generation = issuer.generation;
                        let tree = UiTree::from_host_value_with_assets(
                            &value,
                            limits,
                            |action| {
                                if !issuer.declared_actions.contains(action) {
                                    return Err(RuntimeError::new(
                                        RuntimeErrorCode::UiTreeInvalid,
                                        format!(
                                            "the UI view `{contribution}` references undeclared action `{action}`"
                                        ),
                                    ));
                                }
                                let binding = UiActionBinding::new(
                                    instance_id.clone(),
                                    issuer.scope_id,
                                    issuer.plugin_id.clone(),
                                    issuer.generation,
                                    contribution.clone(),
                                    action,
                                    next_revision,
                                );
                                Ok(next_bindings.issue(binding))
                            },
                            |handle| {
                                assets.resolve_tree_asset(
                                    &asset_instance,
                                    asset_scope,
                                    &asset_plugin,
                                    asset_generation,
                                    handle,
                                )
                            },
                        );
                        match tree {
                            Err(error) => {
                                let failure = UiRenderFailure {
                                    contribution_id: contribution_id.clone(),
                                    generation,
                                    error,
                                };
                                if let Some(view) = state.views.get_mut(&contribution_id) {
                                    view.failure = Some(failure.clone());
                                }
                                UiRenderOutcome::Failed(failure)
                            }
                            Ok(tree) => {
                                let refreshed = refresh_peer_views(
                                    &state,
                                    &mut next_bindings,
                                    next_revision,
                                    Some(&contribution_id),
                                );
                                if let Some(view) = state.views.get_mut(&contribution_id) {
                                    view.failure = None;
                                }
                                let snapshot =
                                    UiViewSnapshot::new(contribution_id.clone(), slot, title, tree);
                                let revision =
                                    state.store.publish_with_refresh(snapshot, refreshed);
                                state.bindings = next_bindings;
                                UiRenderOutcome::Published { revision }
                            }
                        }
                    }
                },
            }
        };
        if let UiRenderOutcome::Published { revision } = &outcome {
            self.shared.notify_revision(*revision);
        }
        outcome
    }

    /// Publishes a test view directly into the committed store.
    ///
    /// Runtime unit tests use this to simulate a committed snapshot without a
    /// Lua render; it bypasses token issuance and notifies revision waiters
    /// exactly like a committed publication.
    #[cfg(test)]
    pub(crate) fn test_publish_view(&self, view: UiViewSnapshot) -> u64 {
        let revision = {
            let mut state = lock(&self.shared.state);
            let _epoch = state.bump_activity();
            state.store.publish(view)
        };
        self.shared.notify_revision(revision);
        revision
    }

    /// Runs a closure against the live action binding table in unit tests.
    #[cfg(test)]
    pub(crate) fn with_bindings_for_test<R>(
        &self,
        update: impl FnOnce(&mut UiActionBindings) -> R,
    ) -> R {
        let mut state = lock(&self.shared.state);
        update(&mut state.bindings)
    }
}

fn refresh_peer_views(
    state: &SchedulerState,
    next_bindings: &mut UiActionBindings,
    next_revision: u64,
    skip: Option<&UiContributionId>,
) -> Vec<UiViewSnapshot> {
    let snapshot = state.store.snapshot();
    let mut refreshed = Vec::new();
    for view in snapshot.views() {
        if Some(view.contribution_id()) == skip {
            continue;
        }
        let mut replacements = HashMap::new();
        let mut old_tokens = Vec::new();
        for token in view.tree().action_tokens() {
            if replacements.contains_key(&token) {
                continue;
            }
            let Some(binding) = state.bindings.binding(token) else {
                continue;
            };
            if binding.instance_id() != state.store.instance_id()
                || binding.contribution_id() != view.contribution_id()
            {
                continue;
            }
            let next_binding = UiActionBinding::new(
                binding.instance_id().clone(),
                binding.scope_id(),
                binding.plugin_id().clone(),
                binding.generation(),
                binding.contribution_id().clone(),
                binding.action(),
                next_revision,
            );
            let new_token = next_bindings.issue(next_binding);
            let _previous = replacements.insert(token, new_token);
            old_tokens.push(token);
        }
        if replacements.is_empty() {
            continue;
        }
        for old_token in old_tokens {
            let _removed = next_bindings.revoke_token(old_token);
        }
        let mut tree = view.tree().clone();
        tree.remap_actions(&replacements);
        refreshed.push(UiViewSnapshot::new(
            view.contribution_id().clone(),
            view.slot(),
            view.title().map(str::to_owned),
            tree,
        ));
    }
    refreshed
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;
    use std::task::{Context, Poll, Wake, Waker};

    use async_trait::async_trait;
    use freya_kernel::KernelName;
    use tokio::sync::{mpsc, Semaphore};

    use super::*;
    use crate::error::RuntimeErrorCode;
    use crate::ui::{UiKey, UiNode, UiStyle};

    type RenderFuture = Pin<Box<dyn Future<Output = Result<UiTree, RuntimeError>> + Send>>;
    type RenderFn = dyn Fn(UiRenderRequest) -> RenderFuture + Send + Sync;

    struct FakeProvider {
        render: Box<RenderFn>,
    }

    impl FakeProvider {
        fn new<F>(render: F) -> Self
        where
            F: Fn(UiRenderRequest) -> RenderFuture + Send + Sync + 'static,
        {
            Self {
                render: Box::new(render),
            }
        }
    }

    #[async_trait]
    impl UiViewProvider for FakeProvider {
        async fn render(&self, request: UiRenderRequest) -> Result<UiTree, RuntimeError> {
            (self.render)(request).await
        }
    }

    struct CountingWaker {
        wakes: AtomicUsize,
    }

    impl CountingWaker {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                wakes: AtomicUsize::new(0),
            })
        }

        fn count(&self) -> usize {
            self.wakes.load(Ordering::SeqCst)
        }

        fn waker(self: &Arc<Self>) -> Waker {
            Waker::from(Arc::clone(self))
        }
    }

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            let _previous = self.wakes.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let _previous = self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn test_instance() -> AppInstanceId {
        AppInstanceId::from_name(KernelName::from_string(
            "freya.instance.schedule".to_owned(),
        ))
    }

    fn text_tree(text: &str) -> UiTree {
        UiTree::new(UiNode::Text {
            key: UiKey::new("root"),
            text: text.to_owned(),
            style: UiStyle::default(),
        })
    }

    fn text_of(tree: &UiTree) -> &str {
        match tree.root() {
            UiNode::Text { text, .. } => text,
            _ => panic!("the test tree root must be a text node"),
        }
    }

    fn registration(id: &str, slot: UiSlot, title: Option<&str>) -> UiViewRegistration {
        UiViewRegistration::new(UiContributionId::from(id), slot, title.map(str::to_owned))
    }

    fn immediate_provider() -> Arc<FakeProvider> {
        Arc::new(FakeProvider::new(|request| {
            let text = format!(
                "{}@{}",
                request.contribution_id(),
                request.generation().value()
            );
            Box::pin(async move { Ok(text_tree(&text)) })
        }))
    }

    fn scheduler_with(provider: Arc<FakeProvider>) -> UiRenderScheduler {
        UiRenderScheduler::new(test_instance(), provider)
    }

    fn expect_job(scheduler: &UiRenderScheduler, id: &str) -> UiRenderJob {
        match scheduler.next_job() {
            Some(job) => {
                assert_eq!(job.contribution_id(), &UiContributionId::from(id));
                job
            }
            None => panic!("expected a runnable render job for {id}"),
        }
    }

    fn expect_published(outcome: UiRenderOutcome) -> u64 {
        match outcome {
            UiRenderOutcome::Published { revision } => revision,
            other => panic!("expected a published outcome, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn successful_renders_publish_snapshots_and_advance_revisions() {
        let scheduler = scheduler_with(immediate_provider());
        assert_eq!(scheduler.instance_id(), &test_instance());
        assert_eq!(scheduler.revision(), 0);
        assert!(scheduler.snapshot().views().is_empty());
        assert!(scheduler.is_idle());
        assert!(scheduler.next_job().is_none());

        let main_generation =
            scheduler.register_view(registration("chat.main", UiSlot::Main, Some("Chat")));
        let status_generation =
            scheduler.register_view(registration("chat.status", UiSlot::Status, None));
        assert!(main_generation < status_generation);
        assert!(scheduler.is_dirty(&UiContributionId::new("chat.main")));
        assert!(scheduler.is_dirty(&UiContributionId::new("chat.status")));
        assert!(!scheduler.is_idle());

        let outcomes = scheduler.run_until_idle().await;
        assert_eq!(
            outcomes,
            vec![
                UiRenderOutcome::Published { revision: 1 },
                UiRenderOutcome::Published { revision: 2 },
            ],
            "renders run in deterministic contribution id order"
        );
        assert!(scheduler.is_idle());
        assert_eq!(scheduler.revision(), 2);

        let snapshot = scheduler.snapshot();
        assert_eq!(snapshot.revision(), 2);
        assert_eq!(snapshot.views().len(), 2);
        let main = &snapshot.views()[0];
        assert_eq!(main.contribution_id(), &UiContributionId::new("chat.main"));
        assert_eq!(main.slot(), UiSlot::Main);
        assert_eq!(main.title(), Some("Chat"));
        assert_eq!(
            text_of(main.tree()),
            format!("chat.main@{}", main_generation.value())
        );
        let status = &snapshot.views()[1];
        assert_eq!(
            status.contribution_id(),
            &UiContributionId::new("chat.status")
        );
        assert_eq!(status.slot(), UiSlot::Status);
        assert_eq!(status.title(), None);
        assert_eq!(
            text_of(status.tree()),
            format!("chat.status@{}", status_generation.value())
        );
        assert!(!scheduler.is_dirty(&UiContributionId::new("chat.main")));
        assert!(!scheduler.is_dirty(&UiContributionId::new("chat.status")));
        assert!(scheduler.render_failures().is_empty());

        assert!(
            scheduler.mark_dirty(&UiContributionId::new("chat.main")),
            "invalidating a registered contribution requests a render"
        );
        let job = expect_job(&scheduler, "chat.main");
        assert!(
            job.generation() > main_generation,
            "an invalidation advances the generation fence"
        );
        let revision = expect_published(scheduler.complete(job, Ok(text_tree("updated"))));
        assert_eq!(revision, 3);
        let snapshot = scheduler.snapshot();
        assert_eq!(snapshot.revision(), 3);
        assert_eq!(snapshot.views().len(), 2);
        assert_eq!(text_of(snapshot.views()[0].tree()), "updated");
        assert_eq!(
            text_of(snapshot.views()[1].tree()),
            format!("chat.status@{}", status_generation.value())
        );
    }

    #[tokio::test]
    async fn invalidations_during_an_in_flight_render_coalesce_to_one_latest_render() {
        let scheduler = scheduler_with(immediate_provider());
        let contribution = UiContributionId::new("chat.main");
        let first_generation =
            scheduler.register_view(registration("chat.main", UiSlot::Main, Some("Chat")));
        let first_job = expect_job(&scheduler, "chat.main");
        assert_eq!(first_job.generation(), first_generation);
        assert!(scheduler.is_in_flight(&contribution));

        assert!(scheduler.mark_dirty(&contribution));
        assert!(scheduler.mark_dirty(&contribution));
        assert!(scheduler.mark_dirty(&contribution));
        assert!(
            scheduler.next_job().is_none(),
            "invalidations must not start a second in-flight render"
        );
        assert!(scheduler.is_in_flight(&contribution));

        assert_eq!(
            scheduler.complete(first_job, Ok(text_tree("stale"))),
            UiRenderOutcome::DiscardedStale
        );
        assert_eq!(
            scheduler.revision(),
            0,
            "a stale result must never publish into the store"
        );
        assert!(scheduler.snapshot().views().is_empty());
        assert!(scheduler.is_dirty(&contribution));
        assert!(scheduler.render_failure(&contribution).is_none());
        assert!(!scheduler.is_idle());

        let latest_job = expect_job(&scheduler, "chat.main");
        assert!(
            latest_job.generation() > first_generation,
            "the pending render captures the latest generation fence"
        );
        assert!(
            scheduler.next_job().is_none(),
            "three invalidations coalesce into one pending re-render"
        );
        assert_eq!(
            latest_job.generation().value(),
            first_generation.value() + 3
        );
        let revision = expect_published(scheduler.complete(latest_job, Ok(text_tree("latest"))));
        assert_eq!(revision, 1);
        assert_eq!(text_of(scheduler.snapshot().views()[0].tree()), "latest");
        assert!(!scheduler.is_dirty(&contribution));
        assert!(scheduler.is_idle());
    }

    #[tokio::test]
    async fn gated_provider_allows_only_one_in_flight_render_per_contribution() {
        let (started, mut requests) = mpsc::unbounded_channel::<UiRenderRequest>();
        let permits = Arc::new(Semaphore::new(0));
        let provider = Arc::new(FakeProvider::new({
            let started = started.clone();
            let permits = Arc::clone(&permits);
            move |request| {
                let started = started.clone();
                let permits = Arc::clone(&permits);
                Box::pin(async move {
                    let _sent = started.send(request.clone());
                    let _permit = match permits.acquire().await {
                        Ok(permit) => permit,
                        Err(_) => {
                            return Err(RuntimeError::new(
                                RuntimeErrorCode::ProviderFailed,
                                "the test render gate closed",
                            ));
                        }
                    };
                    Ok(text_tree(&format!(
                        "rendered@{}",
                        request.generation().value()
                    )))
                })
            }
        }));
        let scheduler = scheduler_with(provider);
        let contribution = UiContributionId::new("chat.main");
        let first_generation =
            scheduler.register_view(registration("chat.main", UiSlot::Main, None));

        let first_render = tokio::spawn({
            let scheduler = scheduler.clone();
            async move { scheduler.run_once().await }
        });
        let first_request = match requests.recv().await {
            Some(request) => request,
            None => panic!("the gated provider did not receive the first render"),
        };
        assert_eq!(first_request.contribution_id(), &contribution);
        assert_eq!(first_request.generation(), first_generation);

        assert!(scheduler.mark_dirty(&contribution));
        assert!(scheduler.mark_dirty(&contribution));
        assert!(scheduler.is_in_flight(&contribution));
        let second_attempt = tokio::spawn({
            let scheduler = scheduler.clone();
            async move { scheduler.run_once().await }
        });
        assert!(
            matches!(second_attempt.await, Ok(None)),
            "a second worker must not start another render while one is in flight"
        );
        assert!(
            scheduler.next_job().is_none(),
            "the scheduler has no runnable job while the gated render is outstanding"
        );

        permits.add_permits(1);
        let first_outcome = match first_render.await {
            Ok(outcome) => outcome,
            Err(_) => panic!("the gated render task did not finish"),
        };
        assert_eq!(first_outcome, Some(UiRenderOutcome::DiscardedStale));
        assert_eq!(scheduler.revision(), 0);
        assert!(scheduler.is_dirty(&contribution));

        let latest_render = tokio::spawn({
            let scheduler = scheduler.clone();
            async move { scheduler.run_once().await }
        });
        let latest_request = match requests.recv().await {
            Some(request) => request,
            None => panic!("the gated provider did not receive the latest render"),
        };
        assert_eq!(latest_request.contribution_id(), &contribution);
        assert!(latest_request.generation() > first_generation);
        permits.add_permits(1);
        let latest_outcome = match latest_render.await {
            Ok(outcome) => outcome,
            Err(_) => panic!("the latest render task did not finish"),
        };
        assert_eq!(
            latest_outcome,
            Some(UiRenderOutcome::Published { revision: 1 })
        );
        assert!(scheduler.is_idle());
        assert_eq!(
            text_of(scheduler.snapshot().views()[0].tree()),
            format!("rendered@{}", latest_request.generation().value())
        );
        assert!(
            requests.try_recv().is_err(),
            "the two invalidations produced only one pending render"
        );
    }

    #[tokio::test]
    async fn a_replacement_fences_an_in_flight_render_and_updates_metadata_on_publish() {
        let scheduler = scheduler_with(immediate_provider());
        let contribution = UiContributionId::new("chat.main");
        let _first_generation =
            scheduler.register_view(registration("chat.main", UiSlot::Panel, Some("Old")));
        let first_job = expect_job(&scheduler, "chat.main");
        expect_published(scheduler.complete(first_job, Ok(text_tree("first"))));
        assert_eq!(scheduler.revision(), 1);

        scheduler.mark_dirty(&contribution);
        let fenced_job = expect_job(&scheduler, "chat.main");
        let replacement_generation =
            scheduler.register_view(registration("chat.main", UiSlot::Main, Some("New")));
        assert!(replacement_generation > fenced_job.generation());
        assert!(scheduler.is_dirty(&contribution));
        assert!(scheduler.is_in_flight(&contribution));
        assert!(
            scheduler.next_job().is_none(),
            "the fenced render still occupies the single in-flight slot"
        );

        let snapshot = scheduler.snapshot();
        assert_eq!(snapshot.revision(), 1);
        assert_eq!(snapshot.views()[0].slot(), UiSlot::Panel);
        assert_eq!(snapshot.views()[0].title(), Some("Old"));
        assert_eq!(text_of(snapshot.views()[0].tree()), "first");

        assert_eq!(
            scheduler.complete(fenced_job, Ok(text_tree("stale"))),
            UiRenderOutcome::DiscardedStale
        );
        assert_eq!(scheduler.revision(), 1);
        assert_eq!(text_of(scheduler.snapshot().views()[0].tree()), "first");

        let replacement_job = expect_job(&scheduler, "chat.main");
        assert_eq!(replacement_job.generation(), replacement_generation);
        let revision =
            expect_published(scheduler.complete(replacement_job, Ok(text_tree("second"))));
        assert_eq!(revision, 2);
        let snapshot = scheduler.snapshot();
        assert_eq!(snapshot.views()[0].slot(), UiSlot::Main);
        assert_eq!(snapshot.views()[0].title(), Some("New"));
        assert_eq!(text_of(snapshot.views()[0].tree()), "second");
    }

    #[tokio::test]
    async fn a_removed_contribution_discards_its_in_flight_render_result() {
        let scheduler = scheduler_with(immediate_provider());
        let contribution = UiContributionId::new("chat.main");
        let _generation = scheduler.register_view(registration("chat.main", UiSlot::Main, None));
        let job = expect_job(&scheduler, "chat.main");

        assert_eq!(scheduler.remove_view(&contribution), None);
        assert_eq!(
            scheduler.complete(job, Ok(text_tree("late"))),
            UiRenderOutcome::DiscardedRemoved
        );
        assert_eq!(scheduler.revision(), 0);
        assert!(scheduler.snapshot().views().is_empty());
        assert!(!scheduler.is_dirty(&contribution));
        assert!(!scheduler.mark_dirty(&contribution));
        assert!(scheduler.next_job().is_none());
        assert!(scheduler.is_idle());

        let _next_generation =
            scheduler.register_view(registration("chat.main", UiSlot::Main, None));
        let published_job = expect_job(&scheduler, "chat.main");
        expect_published(scheduler.complete(published_job, Ok(text_tree("first"))));
        assert_eq!(scheduler.revision(), 1);
        scheduler.mark_dirty(&contribution);
        let in_flight_job = expect_job(&scheduler, "chat.main");
        assert_eq!(scheduler.remove_view(&contribution), Some(2));
        assert_eq!(scheduler.revision(), 2);
        assert!(scheduler.snapshot().views().is_empty());
        assert_eq!(
            scheduler.complete(in_flight_job, Ok(text_tree("late again"))),
            UiRenderOutcome::DiscardedRemoved
        );
        assert_eq!(scheduler.revision(), 2);
        assert!(scheduler.snapshot().views().is_empty());
    }

    #[tokio::test]
    async fn re_registering_a_removed_contribution_waits_for_and_fences_the_old_render() {
        let scheduler = scheduler_with(immediate_provider());
        let contribution = UiContributionId::new("chat.main");
        let first_generation =
            scheduler.register_view(registration("chat.main", UiSlot::Main, None));
        let old_job = expect_job(&scheduler, "chat.main");
        assert_eq!(scheduler.remove_view(&contribution), None);

        let second_generation =
            scheduler.register_view(registration("chat.main", UiSlot::Main, None));
        assert!(second_generation > first_generation);
        assert!(
            scheduler.next_job().is_none(),
            "the old render still holds the single in-flight slot for the contribution"
        );
        assert!(scheduler.is_in_flight(&contribution));
        assert_eq!(
            scheduler.complete(old_job, Ok(text_tree("old"))),
            UiRenderOutcome::DiscardedStale
        );
        assert_eq!(scheduler.revision(), 0);
        assert!(scheduler.snapshot().views().is_empty());

        let new_job = expect_job(&scheduler, "chat.main");
        assert_eq!(new_job.generation(), second_generation);
        let revision = expect_published(scheduler.complete(new_job, Ok(text_tree("new"))));
        assert_eq!(revision, 1);
        assert_eq!(text_of(scheduler.snapshot().views()[0].tree()), "new");
    }

    #[tokio::test]
    async fn a_failed_render_keeps_the_last_tree_records_diagnostics_and_waits_for_retry() {
        let scheduler = scheduler_with(immediate_provider());
        let contribution = UiContributionId::new("chat.main");
        let _generation =
            scheduler.register_view(registration("chat.main", UiSlot::Main, Some("Chat")));
        let first_job = expect_job(&scheduler, "chat.main");
        expect_published(scheduler.complete(first_job, Ok(text_tree("good"))));
        assert_eq!(scheduler.revision(), 1);

        scheduler.mark_dirty(&contribution);
        let failed_job = expect_job(&scheduler, "chat.main");
        let failed_generation = failed_job.generation();
        let failure = match scheduler.complete(
            failed_job,
            Err(RuntimeError::new(
                RuntimeErrorCode::ProviderFailed,
                "the view callback failed",
            )),
        ) {
            UiRenderOutcome::Failed(failure) => failure,
            other => panic!("expected a failed outcome, got {other:?}"),
        };
        assert_eq!(failure.contribution_id(), &contribution);
        assert_eq!(failure.generation(), failed_generation);
        assert_eq!(failure.error().code(), RuntimeErrorCode::ProviderFailed);
        assert_eq!(failure.error().message(), "the view callback failed");

        let snapshot = scheduler.snapshot();
        assert_eq!(snapshot.revision(), 1);
        assert_eq!(snapshot.views().len(), 1);
        assert_eq!(text_of(snapshot.views()[0].tree()), "good");
        assert!(scheduler.is_dirty(&contribution));
        assert_eq!(
            scheduler.render_failure(&contribution),
            Some(failure.clone())
        );
        assert_eq!(scheduler.render_failures(), vec![failure]);
        assert!(
            scheduler.next_job().is_none(),
            "a failed generation is not retried automatically"
        );
        assert!(scheduler.is_idle());
        assert!(scheduler.run_once().await.is_none());

        assert!(
            scheduler.mark_dirty(&contribution),
            "a new invalidation is the explicit retry path"
        );
        let retry_job = expect_job(&scheduler, "chat.main");
        assert!(retry_job.generation() > failed_generation);
        let revision = expect_published(scheduler.complete(retry_job, Ok(text_tree("recovered"))));
        assert_eq!(revision, 2);
        let snapshot = scheduler.snapshot();
        assert_eq!(snapshot.revision(), 2);
        assert_eq!(text_of(snapshot.views()[0].tree()), "recovered");
        assert!(scheduler.render_failure(&contribution).is_none());
        assert!(scheduler.render_failures().is_empty());
        assert!(!scheduler.is_dirty(&contribution));
        assert!(scheduler.is_idle());
    }

    #[tokio::test]
    async fn a_failed_first_render_publishes_no_view_until_retried() {
        let scheduler = scheduler_with(immediate_provider());
        let contribution = UiContributionId::new("chat.main");
        scheduler.register_view(registration("chat.main", UiSlot::Main, None));
        let job = expect_job(&scheduler, "chat.main");
        let failed = scheduler.complete(
            job,
            Err(RuntimeError::new(
                RuntimeErrorCode::UiTreeInvalid,
                "invalid tree",
            )),
        );
        assert!(matches!(failed, UiRenderOutcome::Failed(_)));
        assert_eq!(scheduler.revision(), 0);
        assert!(scheduler.snapshot().views().is_empty());
        assert!(scheduler.is_dirty(&contribution));
        assert_eq!(
            scheduler
                .render_failure(&contribution)
                .map(|failure| failure.error().code()),
            Some(RuntimeErrorCode::UiTreeInvalid)
        );

        scheduler.mark_dirty(&contribution);
        let retry = expect_job(&scheduler, "chat.main");
        expect_published(scheduler.complete(retry, Ok(text_tree("first valid"))));
        assert_eq!(scheduler.revision(), 1);
        assert_eq!(scheduler.snapshot().views().len(), 1);
        assert!(scheduler.render_failure(&contribution).is_none());
    }

    #[tokio::test]
    async fn concurrent_snapshot_waiters_wake_on_publish_and_observe_the_new_revision() {
        let scheduler = scheduler_with(immediate_provider());
        scheduler.register_view(registration("chat.main", UiSlot::Main, Some("Chat")));

        let mut waiters = Vec::new();
        for _ in 0..3 {
            let counter = CountingWaker::new();
            let waker = counter.waker();
            let mut waiter = Box::pin(scheduler.wait_for_revision(0));
            let mut context = Context::from_waker(&waker);
            assert!(
                matches!(waiter.as_mut().poll(&mut context), Poll::Pending),
                "a waiter must park until the revision changes"
            );
            assert_eq!(counter.count(), 0);
            waiters.push((waiter, counter));
        }

        let job = expect_job(&scheduler, "chat.main");
        expect_published(scheduler.complete(job, Ok(text_tree("first"))));
        assert_eq!(scheduler.revision(), 1);

        for (mut waiter, counter) in waiters {
            assert!(
                counter.count() > 0,
                "publishing a revision must wake every parked waiter"
            );
            let waker = counter.waker();
            let mut context = Context::from_waker(&waker);
            let snapshot = match waiter.as_mut().poll(&mut context) {
                Poll::Ready(snapshot) => snapshot,
                Poll::Pending => panic!("the woken waiter did not resolve"),
            };
            assert_eq!(snapshot.revision(), 1);
            assert_eq!(text_of(snapshot.views()[0].tree()), "first");
        }
    }

    #[tokio::test]
    async fn waiting_after_an_older_revision_returns_the_current_snapshot_immediately() {
        let scheduler = scheduler_with(immediate_provider());
        scheduler.register_view(registration("chat.main", UiSlot::Main, None));
        let job = expect_job(&scheduler, "chat.main");
        expect_published(scheduler.complete(job, Ok(text_tree("first"))));

        let counter = CountingWaker::new();
        let waker = counter.waker();
        let mut waiter = Box::pin(scheduler.wait_for_revision(0));
        let mut context = Context::from_waker(&waker);
        let snapshot = match waiter.as_mut().poll(&mut context) {
            Poll::Ready(snapshot) => snapshot,
            Poll::Pending => panic!("an already newer revision must not wait"),
        };
        assert_eq!(snapshot.revision(), 1);
        assert_eq!(counter.count(), 0);

        let mut current = Box::pin(scheduler.wait_for_revision(1));
        let mut context = Context::from_waker(&waker);
        assert!(
            matches!(current.as_mut().poll(&mut context), Poll::Pending),
            "waiting for a revision beyond the current one must park"
        );
    }

    #[tokio::test]
    async fn snapshot_waiters_wake_on_removal_and_clear_but_not_empty_clear() {
        let scheduler = scheduler_with(immediate_provider());
        let main = UiContributionId::new("chat.main");
        let status = UiContributionId::new("chat.status");
        scheduler.register_view(registration("chat.main", UiSlot::Main, None));
        scheduler.register_view(registration("chat.status", UiSlot::Status, None));
        let _rendered = scheduler.run_until_idle().await;
        assert_eq!(scheduler.revision(), 2);

        let remove_counter = CountingWaker::new();
        let remove_waker = remove_counter.waker();
        let mut remove_waiter = Box::pin(scheduler.wait_for_revision(2));
        let mut context = Context::from_waker(&remove_waker);
        assert!(matches!(
            remove_waiter.as_mut().poll(&mut context),
            Poll::Pending
        ));
        assert_eq!(scheduler.remove_view(&main), Some(3));
        assert!(remove_counter.count() > 0);
        let snapshot = match remove_waiter.as_mut().poll(&mut context) {
            Poll::Ready(snapshot) => snapshot,
            Poll::Pending => panic!("removing a committed view must wake waiters"),
        };
        assert_eq!(snapshot.revision(), 3);
        assert_eq!(snapshot.views().len(), 1);
        assert_eq!(snapshot.views()[0].contribution_id(), &status);

        let clear_counter = CountingWaker::new();
        let clear_waker = clear_counter.waker();
        let mut clear_waiter = Box::pin(scheduler.wait_for_revision(3));
        let mut context = Context::from_waker(&clear_waker);
        assert!(matches!(
            clear_waiter.as_mut().poll(&mut context),
            Poll::Pending
        ));
        assert_eq!(scheduler.clear(), Some(4));
        assert!(clear_counter.count() > 0);
        let snapshot = match clear_waiter.as_mut().poll(&mut context) {
            Poll::Ready(snapshot) => snapshot,
            Poll::Pending => panic!("clearing committed views must wake waiters"),
        };
        assert_eq!(snapshot.revision(), 4);
        assert!(snapshot.views().is_empty());

        let empty_counter = CountingWaker::new();
        let empty_waker = empty_counter.waker();
        let mut empty_waiter = Box::pin(scheduler.wait_for_revision(4));
        let mut context = Context::from_waker(&empty_waker);
        assert!(matches!(
            empty_waiter.as_mut().poll(&mut context),
            Poll::Pending
        ));
        assert_eq!(scheduler.clear(), None);
        assert_eq!(
            empty_counter.count(),
            0,
            "clearing an empty store does not change the revision or wake waiters"
        );
        assert!(matches!(
            empty_waiter.as_mut().poll(&mut context),
            Poll::Pending
        ));
    }

    #[test]
    fn concurrent_invalidation_and_job_draining_do_not_deadlock() {
        let scheduler = scheduler_with(immediate_provider());
        let alpha = UiContributionId::new("chat.alpha");
        let beta = UiContributionId::new("chat.beta");
        scheduler.register_view(registration("chat.alpha", UiSlot::Main, None));
        scheduler.register_view(registration("chat.beta", UiSlot::Panel, None));

        let barrier = Arc::new(Barrier::new(3));
        std::thread::scope(|scope| {
            for (index, contribution) in [alpha.clone(), beta.clone()].into_iter().enumerate() {
                let scheduler = &scheduler;
                let barrier = Arc::clone(&barrier);
                let contribution = contribution.clone();
                let _spawned = scope.spawn(move || {
                    barrier.wait();
                    for round in 0..250 {
                        let invalidated = scheduler.mark_dirty(&contribution);
                        assert!(invalidated);
                        if let Some(job) = scheduler.next_job() {
                            let text = format!("{index}-{round}");
                            let outcome = scheduler.complete(job, Ok(text_tree(&text)));
                            assert!(matches!(
                                outcome,
                                UiRenderOutcome::Published { .. } | UiRenderOutcome::DiscardedStale
                            ));
                        }
                        let snapshot = scheduler.snapshot();
                        let _revision = snapshot.revision();
                    }
                });
            }
            let scheduler = &scheduler;
            let barrier = Arc::clone(&barrier);
            let observer = scope.spawn(move || {
                barrier.wait();
                for _ in 0..250 {
                    let _revision = scheduler.revision();
                    let _snapshot = scheduler.snapshot();
                    let _idle = scheduler.is_idle();
                }
            });
            if observer.join().is_err() {
                panic!("the observer thread panicked");
            }
        });

        while let Some(job) = scheduler.next_job() {
            let outcome = scheduler.complete(job, Ok(text_tree("drained")));
            assert!(matches!(
                outcome,
                UiRenderOutcome::Published { .. } | UiRenderOutcome::DiscardedStale
            ));
        }
        assert!(scheduler.is_idle());
        assert!(scheduler.render_failures().is_empty());
        assert!(!scheduler.is_dirty(&alpha));
        assert!(!scheduler.is_dirty(&beta));
        let snapshot = scheduler.snapshot();
        assert!(snapshot.revision() > 0);
        assert_eq!(snapshot.views().len(), 2);
    }
}
